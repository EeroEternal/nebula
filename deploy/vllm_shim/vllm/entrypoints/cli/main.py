"""Shim for `vllm ...` and `python -m vllm.entrypoints.cli.main ...`."""

from __future__ import annotations

import os
import shutil
import sys


def build_exec_argv(argv: list[str], binary: str | None = None) -> tuple[str, list[str]]:
    exe = binary or os.environ.get("NEBULA_BIN") or shutil.which("nebula") or "nebula"
    return exe, [exe, "vllm", *argv]


def main(argv: list[str] | None = None) -> None:
    args = sys.argv[1:] if argv is None else argv
    exe, cmd = build_exec_argv(args)
    os.execvp(exe, cmd)


if __name__ == "__main__":
    main()
