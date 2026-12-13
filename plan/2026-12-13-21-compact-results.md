---
status: draft
issue: 21
spec: spec/2026-12-13-21-compact-results.md
tiers:
  1: standard   # new result shape and snippet logic, with golden and property tests
  2: light      # descriptions and docs text
coders:
  1: agy        # owner: "use agy for implementations" (2026-12-13); a provider other than the manager's
  2: agy        # same
reviewers:
  - codex       # plan review (default plan reviewer), and diff review by a provider other than the implementer (agy)
---

# Plan: compact search results by default

## Approved decisions (self-contained)

**Goals:** #21 as revised on 2026-12-13.

| Goal | Target |
| --- | --- |
| G1 | median ≤ 3.0 KB per 10-hit search on the bench set |
| G2 | identical paths and order |
| G3 | `detail: true` byte-identical to today; every compact hit `get`-able with its lines |
| G4 | the compact shape below |
| G5 | `tools/list` ≤ 3.6 KB |
| G6 | docs updated |

### Compact hit (the default)

The fields, in this order:

| Field | When |
| --- | --- |
| `path` | always |
| `type` | always |
| `lines`, or `page`, or `rows` with `sheet` | by chunk kind, exactly as today |
| `symbol` (code) or `heading` (section) | when known |
| `stale: true` | only when true |
| `tier` | private server only |
| `snippet` | always |

- **Dropped from the default:** `title`, `mtime` and `passage`.
- **No score.** The order is the ranking.

### Snippet

- At most **120 characters**, with whitespace collapsed to single spaces.
- **Window:** in `words` and `hybrid` mode, centre it on the first
  case-insensitive occurrence of any query token of 3 or more characters.
  Otherwise take the first 120 characters.
- Cut on `char` boundaries.
- **Encoding:** the `untrusted()` encoding, like `symbol` and `heading`, with
  no `<untrusted-document>` wrapper.
- **Source:** cut from the passage text already read in `hit()`, with no
  extra query.

### `detail` flag and text

- **`SearchArgs.detail: Option<bool>`.** `true` returns today's response,
  byte-identical, with the same `title`, `mtime` and wrapped `passage`.
- **Search description** adds: "Returns short hits. Read a hit with
  `get(path, start, end)` using its lines, or pass `detail: true`."
  `tools/list` must stay ≤ 3.6 KB.
- **`agentInstructions`** in `nix/hm-module.nix` and
  `nix/nixos-module.nix` gets the same rule.
- **`docs/reference.md`:** both shapes, the snippet rule, and `snippet`
  added to the "Untrusted content" list.

## Steps

### 1. Compact hits, the `detail` flag and snippets (`src/mcp.rs`)

- **Change:**
  - Add `detail: Option<bool>` to `SearchArgs` (`mcp.rs:57`).
  - In `hit()` (`mcp.rs:325-394`), build the detailed map exactly as today
    when `detail` is true. Otherwise build the compact map in the order
    above.
  - Add `fn snippet(text: &str, query: &str, mode: SearchMode) -> String`
    next to `head()`.
  - `search()` passes `detail`, the query text and the mode to `hit()`.
  - If #20 is merged first, these changes land in `search_json`.
- **Tests,** in `mcp.rs` tests, using the fixture store:
  - a golden test that `detail: true` equals today's output for 3 queries,
    recorded before the change;
  - a test that compact and detailed responses give the same paths in the
    same order;
  - a shape test for each chunk kind (code, section, page, sheet);
  - snippet tests: centring on a match, a multi-byte character at the
    window edge, a query token not found, and the `<` encoding.
- **Check:** `nix develop -c cargo test mcp::`
- **Traps:**
  - Keep the existing sanitising: `sanitize::label` for symbol, heading and
    sheet, and `untrusted()`.
  - Never emit raw passage text unencoded.
  - Unsafe paths are still skipped (`hit()` start).
- **Deps:** none. Rebase onto #20 if it merged first.

### 2. Tool description, agent rule and docs

- **Change:**
  - the `search` doc comment on the tool (`mcp.rs` around 698-705);
  - `agentInstructions` in `nix/hm-module.nix` and `nix/nixos-module.nix`;
  - `docs/reference.md`, the `search` section and "Untrusted content".
- **Check:**
  - `nix develop -c cargo test`;
  - the `tools/list` size: run `llm-index mcp --tier public`, send
    `tools/list`, and the response is ≤ 3,686 bytes;
  - read `git diff -- docs/`.
- **Traps:** keep the description's untrusted-content warning.
- **Deps:** 1.

### 3. Lead: measure, review, PR

- Run `cargo test`, `cargo clippy --all-targets -- -D warnings` and
  `nix flake check`.
- With #20 merged, run `llm-index bench --json --baseline bench/baseline-2026-12-p620.json`
  for G1 (median bytes) and G2 (top-10 overlap = 1.0 for every query). If
  #20 is not merged yet, use the 10-query script from the spec
  measurement, and re-measure after #20.
- Get the Codex diff review, then open the PR with G1–G6 evidence. The
  deploy is the pin bump in nixos_config, on the owner's OK.

## Tests

| Command | Expected |
| --- | --- |
| `nix develop -c cargo test` | all pass, including the golden, order and snippet tests |
| clippy and `nix flake check` | clean, pass |
| `bench` against the baseline | median ≤ 3.0 KB; top-10 overlap 1.0 |

## Rollback

Revert the merge. Clients get the full shape again. No data changes.
