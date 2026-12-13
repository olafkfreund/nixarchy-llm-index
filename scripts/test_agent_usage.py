#!/usr/bin/env python3
"""Tests for scripts/agent-usage.py against synthetic fixtures."""

from __future__ import annotations

from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
SCRIPT = ROOT / "agent-usage.py"
TESTDATA = ROOT / "testdata"
SENTINEL = "SENTINEL_SECRET_TEXT_999"


def run_cli(*extra_args: str) -> str:
    # Keep fixture date (2026-12-13) in window even as wall-clock advances, while
    # still excluding the 2020-01-01 old fixtures.
    fixture_dt = datetime(2026, 12, 13, 12, 0, 0, tzinfo=timezone.utc)
    days = max(30, (datetime.now(timezone.utc) - fixture_dt).days + 1)
    cmd = [
        sys.executable,
        "-I",
        str(SCRIPT),
        "--days",
        str(days),
        "--claude-dir",
        str(TESTDATA / "claude"),
        "--runs-dir",
        str(TESTDATA / "runs"),
        *extra_args,
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=True)
    return res.stdout


def test_json_and_privacy() -> None:
    raw = run_cli("--json")
    assert SENTINEL not in raw, "sentinel leaked into --json output"

    data = json.loads(raw)

    # Claude transcripts assertions
    c = data["claude"]
    assert c["sessions"] == 2  # main + nested subagent transcript
    assert c["sessions_searched"] == 2
    assert c["search_then_read_sequences"] == 1
    # "hello SENTINEL_SECRET_TEXT_999" is 30 UTF-8 bytes
    assert c["searched_session_median_read_bytes"] == 15  # median of [30, 0]
    assert c["malformed_lines"] == 1
    assert c["tools"] == {
        "Bash": {"calls": 2, "result_bytes": 5},  # + a lone surrogate (3 bytes)
        "Glob": {"calls": 1, "result_bytes": 3},
        "Grep": {"calls": 1, "result_bytes": len(SENTINEL.encode("utf-8"))},
        "Read": {"calls": 1, "result_bytes": 30},
        "mcp__llm-index__search": {"calls": 1, "result_bytes": 4},
    }

    # agent-mcp runs assertions
    r = data["agent_mcp"]
    assert r["runs"] == 3  # run-old (2020) excluded
    assert r["malformed_lines"] == 1
    assert r["unreadable_files"] == 0

    assert r["by_group"] == [
        {
            "backend": "agy",
            "role": "worker",
            "kind": "implement",
            "tool_calls": {
                "mcp_unknown": 1,
                "read_file": 1,
                "run_command": 1,
            },
        },
        {
            "backend": "claude",
            "role": "worker",
            "kind": "implement",
            "tool_calls": {
                "Bash": 1,
                "mcp__llm-index__search": 1,
                "other": 1,  # a path-like tool name is never printed
            },
        },
        {
            "backend": "codex",
            "role": "default",
            "kind": "ask",
            "tool_calls": {
                "commandExecution": 1,
                "llm-index/search": 1,
            },
        },
    ]

    assert r["by_role"] == {
        "default": {
            "runs": 1,
            "runs_with_llm_index": 1,
            "llm_index_share": 1.0,
            "runs_with_mcp_unknown": 0,
        },
        "worker": {
            "runs": 2,
            "runs_with_llm_index": 1,
            "llm_index_share": 0.5,
            "runs_with_mcp_unknown": 1,
        },
    }


def test_text_output_and_privacy() -> None:
    text = run_cli()
    assert SENTINEL not in text, "sentinel leaked into text output"
    assert "malformed=1" in text
    assert "mcp_unknown" in text
    assert "llm-index/search" in text
    assert "default" in text


def main() -> int:
    test_json_and_privacy()
    test_text_output_and_privacy()
    print("test_agent_usage: all assertions passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
