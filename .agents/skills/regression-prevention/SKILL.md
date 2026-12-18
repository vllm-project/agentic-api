---
name: regression-prevention
description: The recurring failure modes behind two months of agentic-api bug fixes, rework, and closed pull requests, with the required evidence and checks for each kind of change. Use before fixing a bug, adding or renaming a wire field, adding validation, changing tool URL/IP policy, touching resource accounting or concurrency, or changing one protocol path.
---

# Regression Prevention

This skill is the short list of mistakes this repository has already paid for. Each section names a failure mode seen
in real commits and pull requests, then the evidence a change must carry so we do not pay for it again. It complements
[agentic-api-engineering](../agentic-api-engineering/SKILL.md) and
[maintainer-standards](../maintainer-standards/SKILL.md); it does not replace them.

## Evidence this list is based on (2026-10-07 .. 2026-12-07)

- 132 non-merge commits: **42 `fix`**, 24 `refactor`, 34 `feat`. About one third of all work was repairing earlier work.
- Fix commits concentrate in the request path: `executor/request.rs`, `types/request_response.rs`, `executor/rehydrate.rs`,
  `executor/compaction.rs`, `executor/upstream.rs`, `storage/types/response.rs`, `executor/engine.rs`.
- Of 21 closed (unmerged) pull requests, most were **duplicate/competing work**, **unverified premises**, or
  **"agent slop"** — new structs and plumbing without a demonstrated requirement.
- The `refactor: ... one owner` series (#501-#505, #549-#552, #607-#634) exists to undo the accretion that caused the
  `preserve`-style bugs below.

## Before writing code: stop the rework at the source

1. **Verify the premise against a real client or a recording.** Do not open a PR for an improbable input found by
   scanning code, and do not assume a field is on the wire because it deserializes. A maintainer comment closing a PR
   as "unnecessary" or "agent slop" is the cost of skipping this step.
2. **Search before you build.** Check open and closed issues and PRs for the same behavior, and inspect the existing
   owner in `types/`, `executor/`, and `tool/`. Two contributors implementing the same fix, and three attempts at one
   `fco_` ID bug, both happened here.
3. **Respect the three-open-PR limit.** Batch low-value edge cases into one issue instead of opening a PR per finding.
4. **One concern per PR.** A fix carries no refactor; a refactor changes no behavior.

## Failure mode 1 — a field or state is lost between request-path stages

**Seen as:** `preserve conversation`, `preserve prompt_cache_options`, `preserve built-in tool declarations`,
`preserve cache breakpoints`, `preserve future Messages parameter variants`, `preserve file-search history`,
`keep cache_salt on compaction`, `keep file_search reasoning before its call`.

The request path is one logical pipeline (rehydrate → request → compaction → upstream → engine → persist), but it is
implemented across several files. Every new field must be threaded through each stage that copies or rebuilds the
payload.

**Required evidence for any new or renamed request/response field:**

- Trace the field through **every** stage that reconstructs the payload, including rehydration, compaction, inlining,
  continuation, upstream forwarding, and persistence.
- Add a round-trip test that fails when the field is dropped at each applicable stage — not only the stage you edited.
- When adding the field, search for the existing lowering/conversion owner; do not add a second copy of the payload.

## Failure mode 2 — invalid input is accepted, then rejected late or silently dropped

**Seen as:** untyped/dropped `safety_identifier`, unsupported `background`/`prompt`/`programmatic tool calling`
accepted, stored turn resending an item, unknown conversation id implicitly created, `allowed_tools` entries skipped.

**Required evidence for any new input or validation:**

- Validate at the boundary and return a typed client error; do not let malformed known variants fall through.
- Add a negative test for the rejected input, and a positive test proving the valid path still works.
- Prefer extending the existing `validate`/`TryFrom` owner over a new ad-hoc check.
- If a field is intentionally opaque or raw-pass-through, say so and test that it is not dropped.

## Failure mode 3 — the same policy is implemented in several places with different normalization

**Seen as:** `web_search` domain filters ignoring the path, `mcp` allowed hosts not matching bracketed/non-canonical
IPv6 or IDN, `web_fetch` admitting IPv6 special-purpose ranges, freshness range ending before it starts.

**Required evidence for URL, host, IP, domain, or freshness policy:**

- Put the rule in one normalizer/policy module and call it from every tool; do not copy the check.
- Test canonical and non-canonical forms (bracketed IPv6, IDN, trailing dot, path, case, whitespace).
- State whether the behavior matches the provider; a policy only this gateway enforces is a compatibility change.

## Failure mode 4 — resource accounting or a guard assumes the happy path

**Seen as:** CORS wildcard origin panicked; streaming headers unbounded without the progress timeout; clean EOF
without `message_stop` treated as success.

**Required evidence when reserving a resource or adding a guard:**

- Release the reservation on **every** exit: success, error, panic, cancellation, and early return. Prefer an RAII
  guard owned by the task, which releases on panic and abort without a side table.
- Add a regression that exercises the non-happy exit, not just success.
- Bound every wait and channel; a panic in a spawned task must not silently strand budget or state.

## Failure mode 5 — a behavior is fixed on one protocol path only

**Seen as:** `store:false` via HTTP vs WebSocket, tool scheduling limits applied to Messages but not Responses,
native server tools passed through on one path, partial usage reported on some error paths, file-search history
preserved on one path.

**Required evidence when changing a behavior:**

- Name every applicable path: Responses HTTP, Responses WebSocket, Messages, streaming vs non-streaming,
  `store: true` vs `store: false`, first round vs continuation, SQLite vs PostgreSQL.
- Either share the implementation or add parity tests for each path the change can reach.
- Do not infer one path's behavior from another; inspect each.

## Failure mode 6 — cross-artifact contract drift

**Seen as:** stale route table and auth scope in docs, capability matrix out of date, a config field added in one
language but not its CLI model (causing CI failure), generated docs not regenerated.

**Required evidence when changing a contract:**

- Update `ARCHITECTURE.md`, the OpenAPI surface, the capability matrix, and any generated CLI docs in the same change.
- If a generator exists, run it and commit the regenerated output; do not hand-edit generated files.
- When a field crosses Rust/Python or config/schema boundaries, update both sides and the tests that read them.

## Failure mode 7 — review findings are deferred or repeated

**Seen as:** the same grouping/normalization bug raised across several review rounds; a rejection rule that was too
broad and would have regressed a derived field; follow-up PRs for a design issue raised in review.

**Required evidence in review:**

- Fix a design issue raised in review in the same PR, and add the exact test the reviewer described.
- When a reviewer gives a concrete input order or reproduction, encode that exact case as a regression.
- Reply with the commit and the test name, not a promise to look again.

## Verification before pushing

Run the repository checks in [agentic-api-engineering verification](../agentic-api-engineering/references/verification.md).
At minimum, for a bug fix:

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
scripts/pr-preflight.sh          # signoff + duplicate search + lint
```

## Related skills

- [agentic-api-engineering](../agentic-api-engineering/SKILL.md) — find the existing owner, typed Rust, docs sync.
- [maintainer-standards](../maintainer-standards/SKILL.md) — what is worth a PR, the three-open-PR limit, protected core.
- [executor-architecture-review](../executor-architecture-review/SKILL.md) — streaming stage ownership.
- [storage-schema-change](../storage-schema-change/SKILL.md) — schema and persistence changes.
