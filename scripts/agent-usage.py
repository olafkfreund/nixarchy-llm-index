#!/usr/bin/env python3
"""Summarize tool usage from Claude Code transcripts and agent-mcp run logs.

Outputs counts and byte sizes only — never message text, tool inputs, or paths.
"""

from __future__ import annotations

import argparse
from collections import defaultdict
from datetime import datetime, timedelta, timezone
import json
import re
from pathlib import Path
import statistics
import sys
from typing import Any

TRACKED_CLAUDE_TOOLS = ("Read", "Grep", "Glob", "Bash")
# Labels come from untrusted logs: print only short identifier-like names, never paths or text.
LABEL_RE = re.compile(r"[A-Za-z][A-Za-z0-9_.:-]{0,47}(/[A-Za-z][A-Za-z0-9_.:-]{0,47})?")
KNOWN_BACKENDS = {"claude", "codex", "agy", "ollama"}
KNOWN_ROLES = {"manager", "reviewer", "worker", "explorer"}
KNOWN_KINDS = {"implement", "review", "ask"}


def safe_label(value: str) -> str:
    return value if LABEL_RE.fullmatch(value) else "other"


def known(value: Any, allowed: set[str], missing: str) -> str:
    if not isinstance(value, str) or not value:
        return missing
    return value if value in allowed else "other"


def parse_iso_utc(value: str) -> datetime | None:
    try:
        dt = datetime.fromisoformat(value)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def is_tracked_claude_tool(name: str) -> bool:
    return name in TRACKED_CLAUDE_TOOLS or name.startswith("mcp__llm-index__")


def tool_result_bytes(content: Any) -> int:
    # surrogatepass: a damaged transcript can carry a lone surrogate; count it, don't crash.
    if isinstance(content, str):
        return len(content.encode("utf-8", "surrogatepass"))
    if isinstance(content, list):
        total = 0
        for item in content:
            if (
                isinstance(item, dict)
                and item.get("type") == "text"
                and isinstance(item.get("text"), str)
            ):
                total += len(item["text"].encode("utf-8", "surrogatepass"))
        return total
    return 0


def analyze_claude(claude_dir: Path, cutoff: datetime) -> dict[str, Any]:
    tool_counts: dict[str, int] = defaultdict(int)
    tool_bytes: dict[str, int] = defaultdict(int)
    malformed_lines = 0
    unreadable_files = 0
    sessions_total = 0
    sessions_searched = 0
    search_then_read_sequences = 0
    searched_session_read_bytes: list[int] = []

    projects_dir = claude_dir / "projects"
    if not projects_dir.is_dir():
        return {
            "sessions": 0,
            "sessions_searched": 0,
            "search_then_read_sequences": 0,
            "searched_session_median_read_bytes": 0,
            "malformed_lines": 0,
            "tools": {},
        }

    # Recursive: subagent and workflow transcripts sit under <project>/<session>/.
    for jsonl_path in sorted(projects_dir.glob("*/**/*.jsonl")):
        if not jsonl_path.is_file():
            continue
        # A file can vanish or be unreadable mid-scan: count it, never print its path.
        try:
            file_mtime = datetime.fromtimestamp(
                jsonl_path.stat().st_mtime, tz=timezone.utc
            )
            lines = jsonl_path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            unreadable_files += 1
            continue
        last_ts: datetime | None = None
        use_id_to_name: dict[str, str] = {}
        session_tool_sequence: list[str] = []
        session_has_in_window_event = False
        session_read_bytes = 0
        session_did_search = False

        for raw in lines:
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                malformed_lines += 1
                continue
            if not isinstance(obj, dict):
                malformed_lines += 1
                continue

            ts_raw = obj.get("timestamp")
            if isinstance(ts_raw, str):
                parsed_ts = parse_iso_utc(ts_raw)
                if parsed_ts is not None:
                    last_ts = parsed_ts
            effective_ts = last_ts if last_ts is not None else file_mtime
            if effective_ts < cutoff:
                continue

            session_has_in_window_event = True
            kind = obj.get("type")
            msg = obj.get("message")
            if not isinstance(msg, dict):
                continue
            content = msg.get("content")
            if not isinstance(content, list):
                continue

            if kind == "assistant":
                for item in content:
                    if not isinstance(item, dict) or item.get("type") != "tool_use":
                        continue
                    name = item.get("name")
                    use_id = item.get("id")
                    if not isinstance(name, str):
                        continue
                    if isinstance(use_id, str):
                        use_id_to_name[use_id] = name
                    session_tool_sequence.append(name)
                    if name in ("Grep", "Glob", "mcp__llm-index__search"):
                        session_did_search = True
                    if is_tracked_claude_tool(name):
                        tool_counts[safe_label(name)] += 1

            elif kind == "user":
                for item in content:
                    if (
                        not isinstance(item, dict)
                        or item.get("type") != "tool_result"
                    ):
                        continue
                    use_id = item.get("tool_use_id")
                    if not isinstance(use_id, str):
                        continue
                    name = use_id_to_name.get(use_id)
                    if name is None or not is_tracked_claude_tool(name):
                        continue
                    nbytes = tool_result_bytes(item.get("content"))
                    tool_bytes[safe_label(name)] += nbytes
                    if name == "Read":
                        session_read_bytes += nbytes

        if not session_has_in_window_event:
            continue

        sessions_total += 1
        for idx, name in enumerate(session_tool_sequence):
            if name in ("Grep", "Glob") and "Read" in session_tool_sequence[idx + 1 : idx + 4]:
                search_then_read_sequences += 1

        if session_did_search:
            sessions_searched += 1
            searched_session_read_bytes.append(session_read_bytes)

    median_read = (
        int(statistics.median(searched_session_read_bytes))
        if searched_session_read_bytes
        else 0
    )
    tools_out = {
        name: {"calls": tool_counts[name], "result_bytes": tool_bytes[name]}
        for name in sorted(set(tool_counts) | set(tool_bytes))
    }
    return {
        "sessions": sessions_total,
        "sessions_searched": sessions_searched,
        "search_then_read_sequences": search_then_read_sequences,
        "searched_session_median_read_bytes": median_read,
        "malformed_lines": malformed_lines,
        "unreadable_files": unreadable_files,
        "tools": tools_out,
    }


def classify_run_tool(backend: str, name: str) -> str:
    if backend == "claude" and name.startswith("mcp__llm-index__"):
        return "llm_index"
    if backend == "codex" and name.startswith("llm-index/"):
        return "llm_index"
    if backend == "agy" and name == "call_mcp_tool":
        return "mcp_unknown"
    if name.startswith("mcp__llm-index__") or name.startswith("llm-index/"):
        return "llm_index"
    return "other"


def analyze_runs(runs_dir: Path, cutoff: datetime) -> dict[str, Any]:
    cutoff_ms = int(cutoff.timestamp() * 1000)
    malformed_lines = 0
    unreadable_files = 0
    runs_total = 0
    grouped_calls: dict[tuple[str, str, str], dict[str, int]] = defaultdict(
        lambda: defaultdict(int)
    )
    role_totals: dict[str, int] = defaultdict(int)
    role_llm_index: dict[str, int] = defaultdict(int)
    role_mcp_unknown: dict[str, int] = defaultdict(int)

    if not runs_dir.is_dir():
        return {
            "runs": 0,
            "malformed_lines": 0,
            "by_group": [],
            "by_role": {},
        }

    for run_dir in sorted(runs_dir.iterdir()):
        if not run_dir.is_dir():
            continue
        meta_path = run_dir / "meta.json"
        if not meta_path.is_file():
            continue
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8", errors="replace"))
        except OSError:
            unreadable_files += 1
            continue
        except json.JSONDecodeError:
            malformed_lines += 1
            continue
        if not isinstance(meta, dict):
            malformed_lines += 1
            continue

        created_at = meta.get("created_at")
        if isinstance(created_at, (int, float)) and created_at < cutoff_ms:
            continue

        req = meta.get("request")
        req = req if isinstance(req, dict) else {}
        backend = known(req.get("backend"), KNOWN_BACKENDS, "unknown")
        role = known(req.get("role"), KNOWN_ROLES, "default")
        kind = known(req.get("kind"), KNOWN_KINDS, "unknown")

        runs_total += 1
        role_totals[role] += 1
        used_llm_index = False
        used_mcp_unknown = False

        events_path = run_dir / "events.ndjson"
        try:
            event_lines = (
                events_path.read_text(encoding="utf-8", errors="replace").splitlines()
                if events_path.is_file()
                else []
            )
        except OSError:
            unreadable_files += 1
            event_lines = []
        for raw in event_lines:
            line = raw.strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                malformed_lines += 1
                continue
            if not isinstance(ev, dict):
                malformed_lines += 1
                continue
            if ev.get("type") != "tool_call":
                continue
            name = ev.get("name")
            if not isinstance(name, str) or not name:
                continue

            cls = classify_run_tool(backend, name)
            if cls == "llm_index":
                used_llm_index = True
            elif cls == "mcp_unknown":
                used_mcp_unknown = True

            reported_name = "mcp_unknown" if cls == "mcp_unknown" else safe_label(name)
            grouped_calls[(backend, role, kind)][reported_name] += 1

        if used_llm_index:
            role_llm_index[role] += 1
        if used_mcp_unknown:
            role_mcp_unknown[role] += 1

    by_group = [
        {
            "backend": backend,
            "role": role,
            "kind": kind,
            "tool_calls": dict(sorted(calls.items())),
        }
        for (backend, role, kind), calls in sorted(grouped_calls.items())
    ]

    by_role = {}
    for role in sorted(role_totals):
        total = role_totals[role]
        with_llm = role_llm_index[role]
        with_unknown = role_mcp_unknown[role]
        by_role[role] = {
            "runs": total,
            "runs_with_llm_index": with_llm,
            "llm_index_share": round(with_llm / total, 4) if total else 0.0,
            "runs_with_mcp_unknown": with_unknown,
        }

    return {
        "runs": runs_total,
        "malformed_lines": malformed_lines,
        "unreadable_files": unreadable_files,
        "by_group": by_group,
        "by_role": by_role,
    }


def format_human(report: dict[str, Any]) -> str:
    lines: list[str] = []
    c = report["claude"]
    lines.append(f"agent-usage: last {report['days']} days")
    lines.append("")
    lines.append(
        f"Claude transcripts: sessions={c['sessions']} searched={c['sessions_searched']} "
        f"search_then_read={c['search_then_read_sequences']} "
        f"median_read_bytes={c['searched_session_median_read_bytes']} "
        f"malformed={c['malformed_lines']}"
    )
    if c["tools"]:
        lines.append(f"  {'tool':<28} {'calls':>6} {'result_bytes':>14}")
        for name, stats in c["tools"].items():
            lines.append(
                f"  {name:<28} {stats['calls']:>6} {stats['result_bytes']:>14}"
            )

    r = report["agent_mcp"]
    lines.append("")
    lines.append(f"agent-mcp runs: runs={r['runs']} malformed={r['malformed_lines']}")
    if r["by_role"]:
        lines.append(
            f"  {'role':<18} {'runs':>5} {'llm_index':>10} {'share':>8} {'mcp_unknown':>12}"
        )
        for role, stats in r["by_role"].items():
            lines.append(
                f"  {role:<18} {stats['runs']:>5} {stats['runs_with_llm_index']:>10} "
                f"{stats['llm_index_share']:>8.2%} {stats['runs_with_mcp_unknown']:>12}"
            )
    if r["by_group"]:
        lines.append("")
        lines.append(f"  {'backend':<10} {'role':<16} {'kind':<10} {'tool':<28} {'calls':>6}")
        for grp in r["by_group"]:
            for tool_name, count in grp["tool_calls"].items():
                lines.append(
                    f"  {grp['backend']:<10} {grp['role']:<16} {grp['kind']:<10} "
                    f"{tool_name:<28} {count:>6}"
                )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Summarize Claude Code and agent-mcp tool usage (counts and sizes only)."
    )
    parser.add_argument("--days", type=int, default=30, help="Lookback window in days")
    parser.add_argument("--json", action="store_true", help="Output one JSON object")
    parser.add_argument(
        "--claude-dir",
        type=Path,
        default=Path.home() / ".claude",
        help="Path to Claude data directory",
    )
    parser.add_argument(
        "--runs-dir",
        type=Path,
        default=Path.home() / ".local" / "state" / "agent-mcp" / "runs",
        help="Path to agent-mcp runs directory",
    )
    args = parser.parse_args(argv)

    if args.days < 0:
        print("--days must be non-negative", file=sys.stderr)
        return 2

    now = datetime.now(timezone.utc)
    cutoff = now - timedelta(days=args.days)

    report = {
        "days": args.days,
        "claude": analyze_claude(args.claude_dir, cutoff),
        "agent_mcp": analyze_runs(args.runs_dir, cutoff),
    }

    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(format_human(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
