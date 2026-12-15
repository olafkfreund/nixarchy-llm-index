# Development

Build, test and change llm-index. Everything runs on `x86_64-linux` with Nix
flakes.

## Dev shell

```sh
nix develop
```

The shell provides `cargo`, `rustc`, `clippy`, `rustfmt`, `pkg-config`,
`pdfium` and `oniguruma`, and sets:

| Variable | Value |
| --- | --- |
| `RUSTONIG_SYSTEM_LIBONIG` | `true`: link the system Oniguruma. |
| `LLM_INDEX_PDFIUM_LIB` | The `libpdfium.so` in the Nix store. |
| `LLM_INDEX_MODEL_DIR` | The embedding model directory in the Nix store. |

Outside the shell the last two are `unset` and the binary cannot read PDFs or
embed text. `llm-index paths` prints the values compiled in.

## Build and run

```sh
nix build            # the package, result/bin/llm-index
cargo build          # inside nix develop
```

## Tests

```sh
cargo test --all-features
cargo clippy --all-features --all-targets
cargo fmt --check
```

`--all-features` includes the test-only `eval` feature (the hidden
`eval-recall` command). The integration tests in `tests/` run the real
binary, workers and databases on temporary fixtures: `e2e.rs` (index then
search), `mcp.rs` (tools over stdio), `parser_crash.rs` (a hostile file fails
only itself) and `selftest.rs` (the sandbox self-test).

## Flake checks

```sh
nix flake check --no-build      # evaluates everything, builds nothing
nix flake check                 # builds and runs every check (slow; VM tests)
nix build .#checks.x86_64-linux.<name>   # one check
```

| Check | What it proves |
| --- | --- |
| `fixture` | Indexes the fixture tree in a sandboxed build and checks recall and what must stay out of the index. |
| `closure` | The package closure is at most 500 MB and still contains pdfium and the model. |
| `modules` | Both modules evaluate with minimal configs and have the documented properties (units, config files, `TasksMax`, assertions). |
| `tier` | The public server never shows private roots, paths or text; the private server sees both. |
| `freshness` | An edited or replaced file is searchable under its new content. |
| `reclassify` | Config changes (a tier change, a removed root, a private root nested in a public one, a new exclusion, a corrupt config) hide files from the public server at once or close it until validated. |
| `sandbox` | The self-test passes under the module; on a kernel without Landlock the unit refuses to start. |
| `access` | Another user cannot read the state directory; modes are `0700` and `0600`; nothing listens on a socket; synced or network state directories are refused; the state directory is not indexed. |
| `watch` | The indexer recovers from an exhausted inotify watch limit and from a queue overflow. |
| `network` | With an NFS share that hangs: at most one worker per share, hits are marked stale, nothing is deleted while the share is away, and a different export at the same path is an identity mismatch. |
| `network-mounts` | Automounts, a tmpfs over a subdirectory, dead shares next to a healthy one, a share mounted after start. |

The VM checks boot NixOS machines and take minutes each. Run one:

```sh
nix build .#checks.x86_64-linux.sandbox -L
```

## Benchmark

`bench/run.sh` builds a 10,000-file corpus and measures indexing time, memory
and latency against the targets. Method and results: [benchmark](benchmark.md).

`llm-index bench` runs the built-in `bench/queries.toml` suite against the
public index and reports per-mode `p50`/`p95` latency and response bytes.
Use `--queries FILE` to choose another suite, `--repeat N` to change the
default of three timed runs, or `--detail` to include full passages and
titles in the measured response. The benchmark skips the query log.

In `--json` output, `first_query_ms` measures the first suite query in hybrid
mode before status and warm-up. `rss_anon_kb` samples `RssAnon` from
`/proc/self/status` at the end and is `null` if unavailable. Public
`top10` entries hold the first 16 hex digits of each path's BLAKE3 hash.
`--baseline FILE` compares top-10 identity and distinct-path overlap.

With the indexer idle, run the exact SQL scan and the side-file search back
to back to measure recall on the same index.

```sh
llm-index bench --exact --json > exact.json
llm-index bench --json --reference exact.json
```

`--reference` reports shared distinct paths divided by distinct reference
top-10 paths for each query and mode. The mean for each mode excludes
queries with missing or empty reference lists.

`--private` is for the owner to run locally only. It searches both tiers
and reports aggregate timings and counts. It excludes paths, hashes and
recall, and conflicts with `--baseline` and `--reference`.

The indexer publishes `vec1-public.bin` and `vec1-private.bin` in the state
folder. Servers map the side files read-only. Newly indexed chunks can take
up to 30 seconds to appear in meaning search. A missing or invalid side
file falls back to the SQL scan and logs one line to stderr per process.

> meaning search: vector side file unavailable, using SQL scan

## Agent usage

```sh
python3 -I scripts/agent-usage.py [--days 30] [--json] [--claude-dir D] [--runs-dir D]
```

This script summarizes tool counts and byte sizes (never message text, tool
inputs or paths) from Claude transcripts (recursively, including subagent
transcripts) and `agent-mcp` run logs. `agy`'s generic `call_mcp_tool` is
reported as `mcp_unknown`.

```sh
python3 -I scripts/test_agent_usage.py
```

## Repository layout

| Path | Contents |
| --- | --- |
| `src/main.rs`, `src/lib.rs` | CLI and library root. |
| `src/index/` | Coordinator: scheduler, shares, state directory, watching, store, validation. |
| `src/worker/` | Sandboxed workers: scan, extract, watch, sandbox setup. |
| `src/extract/` | Parsers per file type. |
| `src/mcp.rs`, `src/rank.rs`, `src/status.rs` | MCP server, search, status. |
| `src/bench.rs`, `src/qlog.rs`, `src/usage.rs` | Search benchmark, query log, usage summary. |
| `scripts/` | Agent usage report script (`agent-usage.py`) and tests. |
| `src/auth.rs`, `src/deny.rs`, `src/sanitize.rs` | Visibility rules, denylist, text sanitizing. |
| `src/db.rs`, `src/embed.rs`, `src/chunk.rs` | Schema, embedding, chunking. |
| `nix/` | Package, shared module options (`config.nix`), the two modules, checks. |
| `share/AGENTS.snippet.md` | Agent instructions shipped in the package and as `agentInstructions`. |
| `tests/` | Integration tests, fixtures, MCP test client. |
| `bench/` | Benchmark corpus and runner. |
| `docs/` | This documentation. |
| `intent/`, `spec/`, `plan/` | Design records, one set per task. |

## Workflow

Work that touches more than one file goes through three files under
`intent/`, `spec/` and `plan/`, one slug per task. Each carries
`status: draft | approved` and links its predecessor. Implementation starts
once the plan is approved. The pull request links all three, and review checks
the diff against the plan.

## Keep the docs in step

A change to an option, a flag, a tool or its parameters updates
[reference](reference.md) and [installation](installation.md) in the same pull
request. A change to the agent snippet updates `share/AGENTS.snippet.md` and
the tool descriptions in `src/mcp.rs` together.
