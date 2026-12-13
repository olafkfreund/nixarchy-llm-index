---
status: approved
issue: 21
spec: spec/2026-12-13-21-compact-results.md
tiers:
  1: "heavy — changes the encoding path of untrusted document text returned to hosted models (security), behind golden and hostile-input tests"
  2: "light — the tool description, the shared agent snippet and docs; checked by a tools/list size test"
coders:
  1: "agy — owner: 'use agy for implementations' (2026-12-13), a provider other than the manager's"
  2: "agy — same"
reviewers:
  - "codex (plan) — default plan reviewer"
  - "agy (plan) — owner asked agy to review the plans too (2026-12-13)"
  - "codex (diff) — a provider other than agy, which implements every step"
---

# Plan: compact search results by default

Goals are in #21, as revised on 2026-12-13.

**Sequencing:** implement after #20 is merged, rebased onto it. `search`
then lives in `Core::search_json`, and `bench` with its baseline file
provides the G1 and G2 evidence.

## Done when

| Goal | Proven by | When |
|---|---|---|
| G1 | `llm-index bench --json --baseline bench/baseline-2026-12-p620.json` on p620: median bytes per 10-hit search ≤ 3,000 | pre-merge |
| G2 | the same run: for every query and mode, the compact ordered top-10 path array equals the baseline's exactly; and a `detail: true` run's ordered arrays equal the compact run's | pre-merge |
| G3 | (a) golden test: `detail: true` raw output byte-identical to the pre-change output; (b) round-trip check: for every hit of the G1 run, `get(path, lines/page/rows)` succeeds | pre-merge |
| G4 | shape tests per chunk kind, plus hostile-snippet tests | pre-merge |
| G5 | test: the `tools/list` response is ≤ 3,686 bytes | pre-merge |
| G6 | `docs/reference.md` and `share/AGENTS.snippet.md` updated | pre-merge |

## Decisions (self-contained)

### Compact hit (the default)

Fields, emitted only when they apply:

| Field | When |
|---|---|
| `path` | always |
| `type` | always |
| `lines`, or `page`, or `rows` plus `sheet` | by chunk kind, exactly as today |
| `symbol` (code) or `heading` (section) | as today, `sanitize::label` plus `untrusted()` |
| `stale: true` | only when true |
| `tier` | private server only |
| `snippet` | always |

- **Not included by default:** `title`, `mtime` and `passage`.
- **No score.** The order is the ranking.
- **Key order is alphabetical,** as today: `serde_json` is built without
  `preserve_order`, so `Map` is a `BTreeMap`. Enabling `preserve_order`
  would change the `detail: true` bytes, which breaks G3. This is a
  deviation from the spec's listed order, recorded below.

### Snippet pipeline, in this order

1. Take the raw chunk text already read in `hit()` (column 11).
2. Strip control characters and collapse every run of whitespace to one
   space.
3. **Find the window:**
   - In `words` and `hybrid` mode, take the first query token of 3 or more
     characters that occurs in the text, compared **ASCII-case-insensitively
     on `char`s**. Never index the original `&str` with offsets from a
     `to_lowercase()` copy, because lowercasing can change lengths.
   - Centre a 120-`char` window on it. Otherwise take the first 120
     `char`s.
   - Window positions are counted in `char`s and converted to byte offsets
     with `char_indices`.
4. **Then** apply `untrusted()` encoding. Escaping happens after cutting,
   so an entity is never split.
5. There is no `<untrusted-document>` wrapper. `detail: true` passages keep
   the wrapper exactly as today.

### `detail` flag and text

- `SearchArgs.detail: Option<bool>`, documented as "full passages and
  titles; default false".
- `detail: true` gives today's response, byte-identical.
- **The search tool description** (doc comment at `mcp.rs:697-699`):
  - add "Returns short hits; read one with `get(path, start, end)` using
    its lines, or pass `detail: true`";
  - name `snippet` in the untrusted-content warning.
  - Shorten other wording if needed, so `tools/list` is ≤ 3,686 bytes.
- **Agent instructions:** edit the shared source `share/AGENTS.snippet.md`
  (lines 11-17 for `search`, and line 25 for the untrusted list), which
  both `nix/hm-module.nix:43` and `nix/nixos-module.nix:49` read. Add
  `detail?`, the compact-then-`get` rule, and `snippet` to the untrusted
  list.
- **`docs/reference.md`, `search` section:** both shapes, the snippet
  rule, `snippet` in "Untrusted content", and the alphabetical key order.

## Steps

1. **`src/mcp.rs` (`SearchArgs` at 57, `hit()` at 325-396, `head()` at
   185-187, `Core::search_json` after #20) and `tests/mcp.rs`.**
   - **Red first:** a golden test that captures the raw pre-change response
     strings for 3 searches, `words`, `hybrid` and `field = "path"`, using
     the fixture with fixed `mtime_ns` from #20 step 1. Commit it alone;
     after the change it becomes the `detail: true` golden.
   - Add `detail` and the compact builder.
   - Add `fn snippet(text: &str, query: &str, mode: SearchMode) -> String`
     per the pipeline.
   - **Update the existing integration tests** that assume full default
     hits, so they pass `detail: true`, and add compact counterparts:
     - `tests/mcp.rs:355-363` (wrapped passage);
     - `tests/mcp.rs:754-765` (`passage`, `title`, `heading`);
     - `tests/mcp.rs:1082-1091` (`title`).
   - **New tests:**
     - compact and `detail` give the same ordered paths;
     - shape per chunk kind (code, section, page, sheet);
     - snippet: centred on a match; `İ` and other length-changing
       characters around the match (no panic, correct window); a
       multi-byte character at the edge; no token found;
     - **hostile text:** `</untrusted-document>`, `<script>` and `&lt;`
       inside a passage give a snippet containing no `<` and no wrapper
       tags, with entities never split.
   - → verify: `nix develop -c cargo test --test mcp` and
     `nix develop -c cargo test`.
   - Traps:
     - never emit raw text without `untrusted()`;
     - the unsafe-path skip at the start of `hit()` stays;
     - `--test mcp` is needed, since the `mcp::` filter misses
       `tests/mcp.rs`.

2. **`src/mcp.rs` (search doc comment 697-699), `share/AGENTS.snippet.md`
   (11-17, 25), `docs/reference.md`.**
   - Write the text per the decisions.
   - → verify:
     - a new test in `tests/mcp.rs` sends `tools/list` and asserts the
       response is ≤ 3,686 bytes;
     - `nix develop -c cargo test`;
     - read `git diff -- docs/ share/`.
   - Traps: keep the existing untrusted-content warning; only extend it.

3. **Lead: measure, review, PR.**
   - Run `cargo test`, `cargo clippy --all-targets -- -D warnings` and
     `nix flake check`.
   - On p620:
     - G1 and G2: `llm-index bench --json --baseline bench/baseline-2026-12-p620.json`,
       plus a `detail: true` run (a `bench --detail` flag, added in this
       step if #20's bench lacks it) to compare ordered arrays;
     - G3(b): a check script that calls `get` for every hit of that run.
   - Get the Codex diff review, then open the PR with the Done-when
     evidence. Deploy is the pin bump in nixos_config, on the owner's OK.

## Tests

| Command | Expected |
| --- | --- |
| `nix develop -c cargo test` (all targets, incl. `--test mcp`) | pass |
| clippy and `nix flake check` | clean, pass |
| `bench --baseline` on p620 | median ≤ 3,000 bytes; ordered top-10 identical for every query |
| `get` round trip over the bench hits | all succeed |

## Rollback

Revert the merge. Clients get the full shape again. No data changes.

## Deviations

- **Key order is alphabetical,** not the spec's listed order. `serde_json`
  has no `preserve_order`, and turning it on would break the byte
  identity of `detail: true` (G3). Found by agy's plan review.

- **Snippet window for a long token:** when the matched token is longer
  than 120 characters, the window starts at the token instead of centring
  inside it, so the reader sees where the identifier begins. Raised by the
  Codex diff review; kept as the lead's decision.

## Evidence

- 1: the golden from #20 (`golden_search_bytes`, raw strings from the
  pre-#21 code) serves as step 1's red-first golden; its constants are
  unchanged and pass with `detail: true` on all 3 calls (G3a).
- 1 red: `cargo test --test mcp compact_search_default_shape` on HEAD
  `src/` → exit 101, the default hit has `passage` and no `snippet`.
- 1: `nix develop -c cargo test` → 245 passed, 0 failed, 1 ignored;
  clippy and `cargo fmt --check` → clean.
- 2: `cargo test --test mcp tools_list_within_byte_budget` → 3,671 bytes
  (budget 3,686, G5); `markdownlint-cli2 docs/reference.md` → 0 errors.
- 3: G1 → `bench --json --baseline bench/baseline-2026-12-p620.json` on
  p620: 72 results, 0 errors, 421 s; the 54 ten-hit searches have a median
  of 2,864 bytes (max 3,178), against 10,637 with `--detail`.
- 3: G2 → compact vs baseline, detail vs baseline, and compact vs detail:
  72 of 72 ordered top-10 arrays identical in each comparison.
- 3: G3(b) → `get` on every hit of the 72 compact searches: 601 of 601
  succeed (597 by lines, 2 by page, 2 without a location).

## Review triage

- **codex-diff r1** (run `f0cc6aaa`): 5 findings. Fixed: `sheet` in the
  agent snippet's `get` guidance; the tools/list test also requires the 4
  tools; `--detail` in both docs. Kept as a deviation: the long-token
  window. Closed by step 3: the p620 evidence.

- **codex-plan r1:** 7 findings, all accepted:
  - exact ordered equality for G2;
  - the existing integration tests moved to `detail` (and hostile
    snippets);
  - the `get` round trip for G3;
  - G1 evidence after #20, with no ad-hoc script;
  - raw-byte golden captured before the change;
  - `snippet` named in the tool warning, and the `detail` description;
  - edit `share/AGENTS.snippet.md` rather than the modules.
- **agy-plan r1:** 8 findings, overlapping. Also accepted:
  - fixed `mtime` for determinism;
  - the UTF-8 and lowercasing trap, with escaping after cutting;
  - the `tools/list` budget;
  - `serde_json` key order, which became a deviation;
  - corrected line references.
