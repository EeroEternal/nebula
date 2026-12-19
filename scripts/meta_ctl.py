#!/usr/bin/env python3
"""Small MetaStore HTTP CLI used by legacy shell helpers (no external deps)."""

import argparse
import base64
import json
import os
import sys
import urllib.error
import urllib.request


def http_base(endpoints: str) -> str:
    first = next((part.strip() for part in endpoints.split(",") if part.strip()), "")
    if not first:
        first = os.environ.get("NEBULA_META_ENDPOINT", "nebula://127.0.0.1:2380")
        first = first.split(",", 1)[0].strip()
    if first.startswith("nebula+https://"):
        return "https://" + first[len("nebula+https://") :].rstrip("/")
    if first.startswith("nebula://"):
        return "http://" + first[len("nebula://") :].rstrip("/")
    if first.startswith("http://") or first.startswith("https://"):
        return first.rstrip("/")
    raise SystemExit(f"unsupported MetaStore endpoint: {first}")


def rpc(base: str, path: str, body: dict | None = None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(
        base + path,
        data=data,
        headers={"Content-Type": "application/json"},
        method="POST" if body is not None else "GET",
    )
    with urllib.request.urlopen(request, timeout=5) as response:
        payload = response.read()
    if not payload:
        return None
    try:
        return json.loads(payload)
    except json.JSONDecodeError:
        return payload.decode("utf-8", errors="replace")


def decode(value_b64: str) -> str:
    return base64.b64decode(value_b64).decode("utf-8", errors="replace")


def cmd_get(base: str, args: argparse.Namespace) -> None:
    if args.prefix:
        result = rpc(base, "/v1/meta/list_prefix", {"prefix": args.key})
        for item in result.get("items", []):
            if args.keys_only:
                print(item["key"])
            else:
                print(item["key"])
                print(decode(item["value_b64"]))
        return
    result = rpc(base, "/v1/meta/get", {"key": args.key})
    if result.get("found"):
        print(decode(result.get("value_b64") or ""))


def cmd_put(base: str, args: argparse.Namespace) -> None:
    encoded = base64.b64encode(args.value.encode()).decode()
    rpc(base, "/v1/meta/put", {"key": args.key, "value_b64": encoded})
    print("OK")


def cmd_del(base: str, args: argparse.Namespace) -> None:
    keys = [args.key]
    if args.prefix:
        result = rpc(base, "/v1/meta/list_prefix", {"prefix": args.key})
        keys = [item["key"] for item in result.get("items", [])]
    for key in keys:
        rpc(base, "/v1/meta/delete", {"key": key})
    print("OK")


def main() -> None:
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--endpoints", default="")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("endpoint", add_help=False).add_argument("target")
    get = sub.add_parser("get", add_help=False)
    get.add_argument("--prefix", action="store_true")
    get.add_argument("--keys-only", action="store_true")
    get.add_argument("--print-value-only", action="store_true")
    get.add_argument("key")
    put = sub.add_parser("put", add_help=False)
    put.add_argument("key")
    put.add_argument("value")
    delete = sub.add_parser("del", add_help=False)
    delete.add_argument("--prefix", action="store_true")
    delete.add_argument("key")
    args, _extra = parser.parse_known_args()
    base = http_base(args.endpoints or os.environ.get("NEBULA_META_ENDPOINT", ""))
    try:
        if args.command == "endpoint":
            rpc(base, "/healthz")
            print("endpoint health: ok")
        elif args.command == "get":
            cmd_get(base, args)
        elif args.command == "put":
            cmd_put(base, args)
        elif args.command == "del":
            cmd_del(base, args)
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        print(f"MetaStore unavailable: {error}", file=sys.stderr)
        raise SystemExit(1) from error


if __name__ == "__main__":
    main()
