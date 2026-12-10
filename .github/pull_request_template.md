## Summary

<!-- One or two sentences: the problem a real client hits (or the provider mismatch a recording shows) and the fix. Link the issue. -->

## Changes by API

<!-- One row per API this PR changes; write "no wire change" for internal changes. -->

| API | What changed |
| --- | --- |
| | |

<!-- For a feature, a refactor, or a change to a specific layer or module, add a "## Flow" section with a small Mermaid diagram of the changed path. If a module or layer is added, also add a "New modules" list and a class diagram as a supplementary document. -->

## Test Plan

<!-- Describe how the changes were tested. -->

<!-- For storage/history changes, address these in Summary and Test Plan:
  - Which existing typed store operation and storage/types conversion does this extend?
  - If adding an entry point, decoder, column, or compatibility path, why cannot the existing owner handle it?
  - Verify plain public item JSON, continuation metadata, item order, and SQL budgets on SQLite/PostgreSQL.
  - Cite existing provider recordings for changed public behavior; never regenerate expectations from the gateway alone.
-->

<!-- Recordings added or updated (scenario and files), the replay test, and the commands run with their results. -->

<!-- Checklist: at most three open PRs per contributor; new code sits in the layer and module that own it; rehydration, engine execution, and persistence stay one path; no new data or threaded arguments on ExecutionContext/RequestContext without an agreed RFC; see .agents/skills/maintainer-standards/SKILL.md. -->
