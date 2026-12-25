#!/usr/bin/env python3
"""prefix-affinity-ab.py — Multi-replica A/B soak for the router's prefix-affinity policy.

Compares `least_pending` against `prefix_affinity` under a multi-turn agent
workload in which every conversation shares a long, strictly growing prompt
prefix. The client measures TTFT / end-to-end latency / SLO goodput, and the
script also scrapes the router's APC counters from `/metrics`.

Measurement rules (docs/ai/agents/engineering.md §15):
- Each strategy owns a **disjoint prefix range**, so one policy's warm APC
  cannot leak into the other policy's measurement.
- Rounds are interleaved (ABBA) to cancel ordering and thermal drift.
- `--reset-cmd` cold-resets the engine between measured rounds. Without it the
  report describes warm-state steady behaviour and says so explicitly.
- Raw per-request samples are written when `--raw-dir` is set.

The stack (MetaStore, Scheduler, Gateway, XEngine replicas) must already be
running. Strategy switching is delegated to `--restart-cmd`, because how a
deployment re-launches Gateway/Router differs per environment. Example:

  --restart-cmd 'NEBULA_ROUTER_STRATEGY={strategy} ./scripts/nebula-stack.sh restart'

Use `--static-strategy` when the deployment is already pinned to one strategy
and you only want to collect one side of the comparison.

Usage:
  python3 scripts/prefix-affinity-ab.py \\
    --model deepseek-v4.1-flash \\
    --prefixes 8 --prefix-words 1024 --turns 4 \\
    --rounds 3 --restart-cmd '...{strategy}...' --out /tmp/ab.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

from verify_bench import VOCAB, percentile, run_one  # noqa: E402

ASSISTANT_PLACEHOLDER = "assistant says the answer is recorded ."
WARM_PREFIX_BASE = 100
MEASURED_PREFIX_BASE = 1_000
# `Router::extract_prefix_seed()` hashes only the first 2048 bytes of a `prompt`
# body. If the shared prefix is shorter than that, each turn's appended tail
# changes the seed and every turn lands on a different owner, which silently
# invalidates the whole measurement.
ROUTER_PREFIX_SEED_BYTES = 2048
SESSION_HEADER = "x-session-id"


# ---------------------------------------------------------------------------
# Workload construction
# ---------------------------------------------------------------------------


def build_prefix(conv_idx: int, words: int) -> str:
    tokens = [f"p{conv_idx}"] + [
        VOCAB[(conv_idx * 31 + i) % len(VOCAB)] for i in range(max(0, words - 1))
    ]
    return " ".join(tokens)


def build_turn_tail(turn: int, words: int) -> str:
    tokens = [f"turn{turn}"] + [
        VOCAB[(turn * 17 + i) % len(VOCAB)] for i in range(max(0, words - 1))
    ]
    return " ".join(tokens)


def run_conversation(conv_idx: int, args: argparse.Namespace) -> list[dict[str, Any]]:
    """Run one multi-turn conversation serially; each turn extends the previous prompt."""
    history = build_prefix(conv_idx, args.prefix_words)
    rows: list[dict[str, Any]] = []
    for turn in range(1, args.turns + 1):
        prompt = f"{history} {build_turn_tail(turn, args.suffix_words)}"
        extra = {SESSION_HEADER: f"conv-{conv_idx}"} if args.session_ids else None
        row = run_one(
            conv_idx * 1_000 + turn,
            args.completions_url,
            args.model,
            prompt,
            args.max_tokens,
            args.api_key or None,
            args.timeout_s,
            extra_headers=extra,
            chat_completions=True,
        )
        row["conv"] = conv_idx
        row["turn"] = turn
        rows.append(row)
        # Extend history so the next turn's prompt strictly contains this one.
        history = f"{prompt} {ASSISTANT_PLACEHOLDER}"
    return rows


# ---------------------------------------------------------------------------
# Metrics scraping
# ---------------------------------------------------------------------------


def scrape_metrics(url: str, timeout_s: float = 10.0, quiet: bool = False) -> dict[str, float]:
    """Return `{metric_line_key: value}` for a Prometheus text endpoint."""
    if not url:
        return {}
    try:
        with urllib.request.urlopen(url, timeout=timeout_s) as resp:
            text = resp.read().decode("utf-8", errors="replace")
    except (urllib.error.URLError, TimeoutError) as exc:
        if not quiet:
            print(f"[prefix-affinity-ab] WARN: cannot scrape {url}: {exc}", file=sys.stderr)
        return {}
    out: dict[str, float] = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, _, raw = line.rpartition(" ")
        try:
            out[key] = float(raw)
        except ValueError:
            continue
    return out


def metric(metrics: dict[str, float], name: str, labels: dict[str, str] | None = None) -> float:
    labels = labels or {}
    for key, value in metrics.items():
        if key == name or key.startswith(name + "{"):
            if all(f'{lk}="{lv}"' in key for lk, lv in labels.items()):
                return value
    return 0.0


def series(metrics: dict[str, float], name: str) -> dict[str, float]:
    """Return `{label_set: value}` for every sample of a labeled metric."""
    prefix = name + "{"
    return {
        key[len(prefix) : -1]: value
        for key, value in metrics.items()
        if key.startswith(prefix) and key.endswith("}")
    }


def scrape_engines(urls: list[str]) -> dict[str, dict[str, Any]]:
    """Return `{url: snapshot}` so before/after pairing cannot misalign."""
    out: dict[str, dict[str, Any]] = {}
    for url in urls:
        m = scrape_metrics(url)
        if not m:
            continue
        hits = metric(m, "xengine:prefix_cache_hits_total")
        queries = metric(m, "xengine:prefix_cache_queries_total")
        hit_rate = metric(m, "xengine:prefix_cache_hit_rate")
        if not hit_rate and queries > 0:
            hit_rate = hits / queries
        out[url] = {
            "prefix_cache_hits_total": hits,
            "prefix_cache_queries_total": queries,
            "prefix_cache_hit_rate": round(hit_rate, 4),
            "kv_cache_usage_perc": round(metric(m, "xengine:kv_cache_usage_perc"), 4),
        }
    return out


# ---------------------------------------------------------------------------
# One measured round
# ---------------------------------------------------------------------------


def classify(rows: list[dict[str, Any]], slo_ttft_ms: float, slo_e2e_ms: float) -> dict[str, Any]:
    ok_rows = [
        r for r in rows if r["status"] == 200 and r["ttft_ms"] is not None and not r.get("error")
    ]
    rejected = sum(1 for r in rows if r["status"] == 429)
    failed = len(rows) - len(ok_rows) - rejected
    slo_ok = [r for r in ok_rows if r["ttft_ms"] <= slo_ttft_ms and r["e2e_ms"] <= slo_e2e_ms]
    ttfts = sorted(r["ttft_ms"] for r in ok_rows)
    return {
        "requests": len(rows),
        "ok": len(ok_rows),
        "rejected_429": rejected,
        "failed_other": failed,
        "slo_ok": len(slo_ok),
        "ttft_p50_ms": percentile(ttfts, 50),
        "ttft_p99_ms": percentile(ttfts, 99),
        "ttft_p999_ms": percentile(ttfts, 99.9),
    }


def run_round(
    strategy: str,
    round_idx: int,
    prefix_base: int,
    args: argparse.Namespace,
) -> dict[str, Any]:
    before = scrape_metrics(args.metrics_url)
    engines_before = scrape_engines(args.engine_metrics)

    wall_t0 = time.perf_counter()
    rows: list[dict[str, Any]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futs = [
            pool.submit(run_conversation, prefix_base + i, args) for i in range(args.prefixes)
        ]
        for fut in concurrent.futures.as_completed(futs):
            rows.extend(fut.result())
    wall_s = max(1e-6, time.perf_counter() - wall_t0)

    after = scrape_metrics(args.metrics_url)
    engines_after = scrape_engines(args.engine_metrics)

    rows.sort(key=lambda r: (r["turn"], r["conv"]))
    overall = classify(rows, args.slo_ttft_ms, args.slo_e2e_ms)

    per_turn: dict[str, dict[str, Any]] = {}
    for turn in range(1, args.turns + 1):
        turn_rows = [r for r in rows if r["turn"] == turn]
        if turn_rows:
            per_turn[str(turn)] = classify(turn_rows, args.slo_ttft_ms, args.slo_e2e_ms)

    warm = classify(
        [r for r in rows if r["turn"] >= 2], args.slo_ttft_ms, args.slo_e2e_ms
    )

    hint_key = {"kind": "prefix_hint"}
    hint_delta = metric(after, "nebula_router_affinity_hit_total", hint_key) - metric(
        before, "nebula_router_affinity_hit_total", hint_key
    )
    cold_delta = metric(after, "nebula_router_prefix_cold_spillover_total") - metric(
        before, "nebula_router_prefix_cold_spillover_total"
    )
    session_delta = metric(
        after, "nebula_router_affinity_hit_total", {"kind": "session"}
    ) - metric(before, "nebula_router_affinity_hit_total", {"kind": "session"})

    engine_delta: list[dict[str, Any]] = []
    for url, eb in engines_before.items():
        ea = engines_after.get(url)
        if not ea:
            continue
        engine_delta.append(
            {
                "url": url,
                "queries_delta": round(
                    ea["prefix_cache_queries_total"] - eb["prefix_cache_queries_total"], 1
                ),
                "hits_delta": round(
                    ea["prefix_cache_hits_total"] - eb["prefix_cache_hits_total"], 1
                ),
                "hit_rate_after": ea["prefix_cache_hit_rate"],
                "kv_cache_usage_perc": ea["kv_cache_usage_perc"],
            }
        )

    if args.raw_dir:
        raw_path = Path(args.raw_dir) / f"{strategy}-round{round_idx}.jsonl"
        raw_path.parent.mkdir(parents=True, exist_ok=True)
        with raw_path.open("w", encoding="utf-8") as fh:
            for row in rows:
                fh.write(json.dumps(row) + "\n")

    return {
        "strategy": strategy,
        "round": round_idx,
        "prefix_base": prefix_base,
        # Without a reset command the first measured round of each strategy is the
        # only cold one; later rounds reuse the same prefix range and are warm.
        "cache_state": (
            "cold-reset" if args.reset_cmd else ("cold" if round_idx <= 1 else "warm")
        ),
        "wall_s": round(wall_s, 2),
        "throughput_rps": round(overall["ok"] / wall_s, 2),
        "goodput_rps": round(overall["slo_ok"] / wall_s, 2),
        "rejection_rate_pct": round(
            (overall["rejected_429"] + overall["failed_other"]) * 100.0 / max(1, overall["requests"]),
            2,
        ),
        "overall": overall,
        "warm_turns": {"turns": f"2..{args.turns}", **warm},
        "per_turn": per_turn,
        "router": {
            "prefix_hint_delta": round(hint_delta, 1),
            "prefix_hint_coverage_pct": round(
                hint_delta * 100.0 / max(1, overall["requests"]), 2
            ),
            "prefix_cold_spillover_delta": round(cold_delta, 1),
            "session_hint_delta": round(session_delta, 1),
        },
        "engines": engine_delta,
        # The exact signal the strategy now routes on, per replica.
        "apc_window": {
            "window_hit_rate": series(after, "nebula_router_prefix_window_hit_rate"),
            "baseline_hit_rate": series(after, "nebula_router_prefix_baseline_hit_rate"),
            "cold": series(after, "nebula_router_prefix_cold"),
        },
    }


# ---------------------------------------------------------------------------
# Orchestration
# ---------------------------------------------------------------------------


def wait_for_metrics(url: str, timeout_s: float) -> bool:
    """Poll `url` at least once, then until `timeout_s` elapses."""
    deadline = time.time() + max(timeout_s, 0.0)
    while True:
        if scrape_metrics(url, quiet=True):
            return True
        if time.time() >= deadline:
            return False
        time.sleep(1)


def apply_strategy(strategy: str, args: argparse.Namespace) -> None:
    if args.static_strategy:
        return
    if not args.restart_cmd:
        raise SystemExit(
            "--restart-cmd or --static-strategy is required: the script cannot "
            "switch NEBULA_ROUTER_STRATEGY on an already running Gateway/Router."
        )
    cmd = args.restart_cmd.format(strategy=strategy)
    print(f"[prefix-affinity-ab] switching to {strategy}: {cmd}")
    subprocess.run(cmd, shell=True, check=True)  # noqa: S602 — user-supplied command
    if not wait_for_metrics(args.metrics_url, args.settle_secs):
        raise SystemExit(f"metrics never came back at {args.metrics_url} after restart")
    time.sleep(args.settle_secs)


def reset_engine(args: argparse.Namespace) -> None:
    if not args.reset_cmd:
        return
    print(f"[prefix-affinity-ab] cold reset: {args.reset_cmd}")
    subprocess.run(args.reset_cmd, shell=True, check=True)  # noqa: S602
    if not wait_for_metrics(args.metrics_url, args.settle_secs):
        raise SystemExit(f"metrics never came back at {args.metrics_url} after reset")
    time.sleep(args.settle_secs)


def abba_order(strategies: list[str], round_idx: int) -> list[str]:
    return strategies if round_idx % 2 == 0 else list(reversed(strategies))


def summarize(rounds: list[dict[str, Any]]) -> dict[str, Any]:
    summary: dict[str, Any] = {}
    for strategy in sorted({r["strategy"] for r in rounds}):
        own = [r for r in rounds if r["strategy"] == strategy]
        warm = [r["warm_turns"] for r in own if r["warm_turns"]["ok"] > 0]
        summary[strategy] = {
            "rounds": len(own),
            # Median of per-round percentiles: robust to a single noisy round.
            "warm_ttft_p50_ms_median": percentile([w["ttft_p50_ms"] for w in warm], 50),
            "warm_ttft_p99_ms_median": percentile([w["ttft_p99_ms"] for w in warm], 50),
            "goodput_rps_median": percentile([r["goodput_rps"] for r in own], 50),
            "throughput_rps_median": percentile([r["throughput_rps"] for r in own], 50),
            "rejection_rate_pct_median": percentile([r["rejection_rate_pct"] for r in own], 50),
            "prefix_hint_coverage_pct_median": percentile(
                [r["router"]["prefix_hint_coverage_pct"] for r in own], 50
            ),
            "prefix_cold_spillover_total": round(
                sum(r["router"]["prefix_cold_spillover_delta"] for r in own), 1
            ),
        }
    return summary


def compare(summary: dict[str, Any]) -> dict[str, Any]:
    base = summary.get("least_pending")
    cand = summary.get("prefix_affinity")
    if not base or not cand:
        return {}
    out: dict[str, Any] = {}
    for key in ("warm_ttft_p50_ms_median", "warm_ttft_p99_ms_median", "goodput_rps_median"):
        b, c = base.get(key), cand.get(key)
        if isinstance(b, (int, float)) and isinstance(c, (int, float)) and b:
            out[f"{key}_delta_pct"] = round((c - b) * 100.0 / b, 2)
    return out


def _fmt(value: Any) -> str:
    return f"{value:.1f}" if isinstance(value, (int, float)) else "n/a"


def print_apc_windows(rounds: list[dict[str, Any]]) -> None:
    """Show the windowed hit rate / baseline of the last round per strategy."""
    latest: dict[str, dict[str, Any]] = {}
    for round_ in rounds:
        if round_["round"] > 0:
            latest[round_["strategy"]] = round_
    printed = False
    for strategy, round_ in latest.items():
        apc = round_.get("apc_window") or {}
        windows = apc.get("window_hit_rate") or {}
        if not windows:
            continue
        if not printed:
            print("\nwindowed APC hit rate per replica (last measured round):")
            printed = True
        baselines = apc.get("baseline_hit_rate") or {}
        cold = apc.get("cold") or {}
        for labels, window in sorted(windows.items()):
            print(
                f"  {strategy:<18}{labels} window={window:.3f} "
                f"baseline={baselines.get(labels, float('nan')):.3f} "
                f"cold={int(cold.get(labels, 0))}"
            )


def print_report(summary: dict[str, Any], comparison: dict[str, Any]) -> None:
    print("\n=== multi-replica prefix-affinity A/B ===")
    header = (
        f"{'strategy':<18}{'warm p50 ms':>12}{'warm p99 ms':>12}"
        f"{'goodput rps':>13}{'hint cover %':>14}{'cold spill':>12}"
    )
    print(header)
    print("-" * len(header))
    for strategy, s in summary.items():
        print(
            f"{strategy:<18}"
            f"{_fmt(s['warm_ttft_p50_ms_median']):>12}"
            f"{_fmt(s['warm_ttft_p99_ms_median']):>12}"
            f"{_fmt(s['goodput_rps_median']):>13}"
            f"{_fmt(s['prefix_hint_coverage_pct_median']):>14}"
            f"{_fmt(s['prefix_cold_spillover_total']):>12}"
        )
    if comparison:
        print("\ndelta (prefix_affinity vs least_pending):")
        for key, value in comparison.items():
            print(f"  {key}: {value:+.2f}%")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def parse_args() -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--gateway-url", default="http://127.0.0.1:8081")
    ap.add_argument(
        "--chat-completions-url",
        "--completions-url",
        dest="completions_url",
        default="",
        help="Override the full /v1/chat/completions URL (--completions-url is a legacy alias)",
    )
    ap.add_argument(
        "--metrics-url", default="", help="Router/gateway /metrics URL (default: <gateway>/metrics)"
    )
    ap.add_argument("--engine-metrics", default="", help="Comma-separated XEngine /metrics URLs")
    ap.add_argument("--model", required=True, help="Served model name exposed by the gateway")
    ap.add_argument("--api-key", default="")
    ap.add_argument(
        "--session-ids",
        action="store_true",
        help="Send x-session-id per conversation so the sticky-anchor path is exercised",
    )
    ap.add_argument("--prefixes", type=int, default=8, help="Concurrent conversations")
    ap.add_argument("--prefix-words", type=int, default=1024)
    ap.add_argument("--suffix-words", type=int, default=24, help="Per-turn appended question words")
    ap.add_argument("--turns", type=int, default=4)
    ap.add_argument(
        "--concurrency", type=int, default=0, help="Worker threads (0 = one per conversation)"
    )
    ap.add_argument("--max-tokens", type=int, default=32)
    ap.add_argument("--timeout-s", type=float, default=120.0)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--warmup-rounds", type=int, default=1)
    ap.add_argument("--strategies", default="least_pending,prefix_affinity")
    ap.add_argument("--static-strategy", default="", help="Only measure this strategy; no restart")
    ap.add_argument(
        "--restart-cmd", default="", help="Shell template applied per strategy; {strategy} substituted"
    )
    ap.add_argument(
        "--reset-cmd", default="", help="Cold-reset command run before every measured round"
    )
    ap.add_argument("--settle-secs", type=float, default=5.0)
    ap.add_argument("--slo-ttft-ms", type=float, default=2000.0)
    ap.add_argument("--slo-e2e-ms", type=float, default=5000.0)
    ap.add_argument("--raw-dir", default="")
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    args.completions_url = (
        args.completions_url or f"{args.gateway_url.rstrip('/')}/v1/chat/completions"
    )
    args.metrics_url = args.metrics_url or f"{args.gateway_url.rstrip('/')}/metrics"
    args.engine_metrics = [u.strip() for u in args.engine_metrics.split(",") if u.strip()]
    args.strategies = [s.strip() for s in args.strategies.split(",") if s.strip()]
    if args.static_strategy:
        args.strategies = [args.static_strategy]
    if args.concurrency <= 0:
        args.concurrency = args.prefixes
    if args.turns < 2:
        ap.error("--turns must be >= 2 so warm-turn TTFT is meaningful")
    if not args.static_strategy and not args.restart_cmd:
        ap.error("either --restart-cmd or --static-strategy is required")
    args.prefix_seed_bytes = len(build_prefix(0, args.prefix_words).encode("utf-8"))
    args.seed_stable_across_turns = args.prefix_seed_bytes >= ROUTER_PREFIX_SEED_BYTES
    if not args.seed_stable_across_turns:
        print(
            f"[prefix-affinity-ab] WARNING: the shared prefix is only "
            f"{args.prefix_seed_bytes} bytes, below the router's "
            f"{ROUTER_PREFIX_SEED_BYTES}-byte seed window. Each turn's tail changes "
            "the Rendezvous seed, so turns will NOT stick to one owner and the warm "
            "TTFT comparison is meaningless. Raise --prefix-words (default 1024).",
            file=sys.stderr,
        )
    return args


def main() -> int:
    args = parse_args()
    all_rounds: list[dict[str, Any]] = []

    if not wait_for_metrics(args.metrics_url, 10):
        print(
            f"[prefix-affinity-ab] ERROR: no metrics at {args.metrics_url}; is the stack up?",
            file=sys.stderr,
        )
        return 2

    if args.warmup_rounds > 0:
        for idx, strategy in enumerate(args.strategies):
            apply_strategy(strategy, args)
            for w in range(args.warmup_rounds):
                print(f"[prefix-affinity-ab] warmup {strategy} #{w + 1}")
                run_round(strategy, -(w + 1), WARM_PREFIX_BASE + 200 * idx, args)

    for round_idx in range(args.rounds):
        for strategy in abba_order(args.strategies, round_idx):
            apply_strategy(strategy, args)
            reset_engine(args)
            base = MEASURED_PREFIX_BASE * (args.strategies.index(strategy) + 1)
            print(f"[prefix-affinity-ab] strategy={strategy} round={round_idx + 1}/{args.rounds}")
            all_rounds.append(run_round(strategy, round_idx + 1, base, args))

    summary = summarize(all_rounds)
    comparison = compare(summary)
    report = {
        "meta": {
            "gateway_url": args.gateway_url,
            "metrics_url": args.metrics_url,
            "model": args.model,
            "prefixes": args.prefixes,
            "prefix_words": args.prefix_words,
            "turns": args.turns,
            "concurrency": args.concurrency,
            "rounds": args.rounds,
            "warmup_rounds": args.warmup_rounds,
            "strategies": args.strategies,
            "session_ids": args.session_ids,
            "prefix_seed_bytes": args.prefix_seed_bytes,
            "seed_stable_across_turns": args.seed_stable_across_turns,
            "engine_metrics": args.engine_metrics,
            "cache_state": (
                "cold-reset before each measured round"
                if args.reset_cmd
                else "no cold reset: round 1 per strategy is cold, later rounds are warm"
            ),
        },
        "rounds": all_rounds,
        "summary": summary,
        "comparison": comparison,
    }
    print_report(summary, comparison)
    print_apc_windows(all_rounds)
    if args.out:
        Path(args.out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.out).write_text(json.dumps(report, indent=2, allow_nan=False), encoding="utf-8")
        print(f"\nJSON report: {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
