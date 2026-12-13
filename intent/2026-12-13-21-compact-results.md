---
status: approved
issue: 21
author: olafkfreund
---

# Intent: compact search results by default

## Problem

A `search` answers with about 1 KB per hit, about 10 KB (≈2.5k tokens) for
10 hits. It sends the full passage of every hit before the agent knows
which one matters. Compare the alternative an agent already has:

- a `Grep` result averages 3.2 KB;
- half of all Grep and Glob calls are followed by a whole-file `Read`
  (27 KB on average).

So search is neither clearly cheaper nor clearly more useful, and agents
seldom choose it. Anthropic's tool guidance recommends concise responses
by default, with detail on request and targeted follow-up calls.

## Proposed outcome

- **Short hits by default.** A search returns short hits: path, lines,
  type, symbol or heading, score, and a snippet of at most 160 characters.
  10 hits come to a median of ≤ 2 KB.
- **Full text on request.** The agent reads the hit with one `get`, or asks
  for today's full hits with `detail: true`.
- **Ranking unchanged.** The same paths in the same order as today.

The measurable goals are G1–G6 in #21, checked with the benchmark from
#20.

## Affected users and systems

- **The `search` MCP tool,** its result shape and description.
- **The agent rule text** (`agentInstructions`).
- **Clients:** every client of the public and private servers (Claude,
  Codex, agy, llm-docs).

## Constraints

- **Ranking and filtering do not change.** Only the shape of each hit
  does.
- **Snippets are untrusted content.** They follow the existing wrapper and
  escaping rules for passages (`docs/reference.md`, "Untrusted content").
- **Nothing lost for existing clients.** `detail: true` is byte-identical to
  today's response.
- **`tools/list` stays ≤ 3.6 KB.** Today it is 3,546 bytes.
- **Depends on #20 for measurement.** The baseline file must exist before
  this PR claims its goals.

## Open questions

1. **Default or opt-in?** Should compact hits be the default, with
   `detail: true` to opt out, or the other way round? **Recommendation:**
   default. Tokens are only saved if agents don't have to know about a flag.
2. **Snippet length:** 160 characters, or adjustable per call?
   **Recommendation:** fixed. Fewer options means a shorter tool
   description.
