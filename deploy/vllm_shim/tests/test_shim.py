"""Unit tests for the zero-dependency vLLM Python entrypoint shim."""

from __future__ import annotations

import importlib
import sys
import unittest
from pathlib import Path

SHIM_ROOT = str(Path(__file__).resolve().parents[1])


class TestVllmShim(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if SHIM_ROOT not in sys.path:
            sys.path.insert(0, SHIM_ROOT)

    def test_cli_main_builds_nebula_vllm_argv(self) -> None:
        cli_main = importlib.import_module("vllm.entrypoints.cli.main")
        exe, cmd = cli_main.build_exec_argv(
            ["serve", "/weights", "-tp", "8", "--port", "8000"],
            binary="/opt/nebula/bin/nebula",
        )
        self.assertEqual(exe, "/opt/nebula/bin/nebula")
        self.assertEqual(
            cmd,
            ["/opt/nebula/bin/nebula", "vllm", "serve", "/weights", "-tp", "8", "--port", "8000"],
        )

    def test_openai_api_server_builds_api_server_argv(self) -> None:
        api_server = importlib.import_module("vllm.entrypoints.openai.api_server")
        exe, cmd = api_server.build_exec_argv(
            ["--model", "/weights", "--tensor-parallel-size", "4"],
            binary="/opt/nebula/bin/nebula",
        )
        self.assertEqual(exe, "/opt/nebula/bin/nebula")
        self.assertEqual(
            cmd,
            [
                "/opt/nebula/bin/nebula",
                "vllm",
                "api-server",
                "--model",
                "/weights",
                "--tensor-parallel-size",
                "4",
            ],
        )


if __name__ == "__main__":
    unittest.main()
