---
status: approved
issue: 21
intent: intent/2026-12-13-21-compact-results.md
---

# Spec: compact search results by default

Approved intent decisions:

- compact is the default;
- the snippet length is fixed.

> **Decision needed: snippet length versus the size goal.** The intent's
> outcome said "≤ 2 KB per 10 hits" and recommended 160-character snippets.
> Measured on 10 real searches (p620, 2026-12-13), those two do not fit
> together. Ten absolute paths alone take most of 2 KB.
>
> | Snippet | Median bytes, 10 hits | vs today (10.7 KB) |
> | --- | --- | --- |
> | none | 1,450 | −86% |
> | 80 | 2,402 | −78% |
> | 120 | 2,798 | −74% |
> | 160 | 3,186 | −70% |
>
> **This spec picks 120 characters, with a goal of ≤ 3.0 KB (−72%).**
> Approving this spec approves that change to #21's G1; the issue will be
> updated to match.

## Design

### Compact hit (the default)

The fields are kept in this order:

| Field | When |
| --- | --- |
| `path` | always (absolute, as today) |
| `type` | always |
| `lines`, or `page`, or `rows` with `sheet` | as today, by chunk kind |
| `symbol` (code) or `heading` (sections) | when known |
| `stale: true` | only when true |
| `tier` | private server only, as today |
| `snippet` | always: at most 120 characters, whitespace collapsed |

- **Dropped from the default:** `title`, `mtime` and `passage`. All three
  come back with `detail: true`.
- **No score.** Ranking returns positions, not scores (`rank::Hit` has
  none). Adding scores would change ranking code, which is out of scope.
  The order is the ranking. #21's G4 is corrected to drop "score".

### Snippet

- It is cut from the passage text the hit query already reads
  (`src/mcp.rs`, `hit()`, column 11), so no extra query is needed.
- **Window:**
  - In `words` and `hybrid` mode, find the first case-insensitive
    occurrence of any query token of 3 or more characters, and centre a
    120-character window on it.
  - Otherwise, take the first 120 characters.
  - Cut on character boundaries, never inside a UTF-8 sequence.
- **Escaping:** the same `untrusted()` encoding as `symbol` and `heading`
  (`<` shown as an entity), without the `<untrusted-document>` wrapper.
  - The wrapper exists to mark the boundary of a long passage.
  - A snippet is a short field, like a heading, and the tool description
    already lists every derived field as untrusted.
  - `detail: true` passages keep the wrapper exactly as today.

### `detail` flag

- `SearchArgs` gains `detail: Option<bool>`, documented as "full passages
  and titles; default false".
- With `detail: true`, the response is byte-identical to today's for the
  same index and arguments.

### Tool text

- **The `search` description** says: "Returns short hits. Read a hit with
  `get(path, start, end)` using its lines, or pass `detail: true`."
  `tools/list` must stay ≤ 3.6 KB (today 3,546 bytes); shorten other text
  if needed.
- **`agentInstructions`** in `nix/hm-module.nix` (and `nix/nixos-module.nix`) gets
  the same one-line rule.

### Docs

`docs/reference.md`, `search` section: both shapes, the snippet rule, and
the "Untrusted content" list gains `snippet`.

## Alternatives rejected

- **Opt-in compact.** It saves nothing unless every agent knows the flag.
  The intent decided on compact by default.
- **Relative paths with a root table**, to save bytes. `get` takes absolute
  paths, so agents would have to join paths themselves, which is error
  prone. It would only save about 0.6 KB.
- **No snippet.** 1.45 KB, but agents can't judge relevance and would
  `get` every hit, which costs more in total.
- **Adding a score.** That is a ranking change, out of scope.

## Risks

- **Clients that parse `passage`.** llm-docs and agents read JSON loosely,
  and none parses fields programmatically. llm-docs answers from what the
  model reads, so a `get` follow-up still works. This is called out in the
  PR.
- **Snippet window misses the match** for meaning-only hits. Accepted: the
  first 120 characters plus the symbol or heading usually identify the
  chunk.
- **Byte goal on other hosts.** razer's shorter paths make it smaller, not
  larger.

## Verification

Measured with `llm-index bench` from #20, against the baseline file:

| Goal | Evidence |
| --- | --- |
| G1 | median ≤ 3.0 KB per 10-hit search on the bench set (revised) |
| G2 | identical top-10 paths and order, compact versus `detail` versus baseline, diffed for every bench query |
| G3 | `detail: true` is byte-identical to today, by a golden test; every compact hit `get`s successfully with its lines or page, by a test over the bench results |
| G4 | the shape test covers every field rule above |
| G5 | `tools/list` ≤ 3.6 KB |
| G6 | `docs/reference.md` is updated |

Plus `cargo test`, clippy and `nix flake check`.
