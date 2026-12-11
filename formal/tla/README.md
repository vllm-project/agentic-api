# TLA+ models of implicit gateway state machines

These models formalize state machines that are **not** declared as explicit enums in the code but emerge from
`Arc<Mutex<_>>` fields, marker sets, `Option` ownership transfers, and `tokio::select!` branches. Each model states
the transition relation as the code implements it and checks the documented contract as an invariant. TLC explores
every reachable state of the finite abstraction and prints a full counterexample trace when an invariant fails.

TLA+ and TLC were created by Leslie Lamport (2013 Turing Award). These models are developer tooling only: they add
no runtime dependencies and change no wire behavior.

## Models

| Model | State machine | Contract checked |
| --- | --- | --- |
| `AgentLifecycle.tla` | multi-agent turn lifecycle, settlement, follow-up handoff, soft interrupts, generation fences | a turn settles at most once; a follow-up activation is not settled by the activation it supersedes; no resurrection under a settled turn id; bounded public output |
| `WsSteering.tla` | WebSocket steering phase machine and accepted-batch ownership | no accepted steer is silently lost; acknowledgements are bounded; a reserved successor always settles or fails; commit is monotonic |
| `PersistenceLedger.tla` | `store: false` policy, pending-call ledger, and checkpoints | checkpoint is written only when a session exists and no conversation exists; unresolved synchronous calls block persistence |
| `OutputItemSlots.tla` | output-item slot identity binding and lenient recovery | a slot's id binding is consistent; lenient recovery does not rebind a live identity |
| `WsControlBudget.tla` | control-task byte reservation accounting | reserved bytes equal outstanding reservations (the `SAFETY = FALSE` config reproduces the leak fixed in #640) |
| `IngestionLifecycle.tla` | synchronous ingestion: response lifecycle + slot identity binding | strict response order; terminal drains all slots; id/index/kind binding immutable; no slot reopening and no clearing of uncertainty (transition properties); lenient done-only is flagged uncertain |
| `WsConnectionLifecycle.tla` | WebSocket connection drain/teardown | drain exits only when task sets empty; no work after drain; every rejected registration owner is joined |
| `RelayDeferred.tla` | `StreamRelay` / `DeferredFrames` delivery | byte account equals buffered frames; repeated/interleaved output indices allowed; within one release window, deferred frames are delivered in index order (recorded delivered sequence with release ids); frames sharing one index keep provider arrival order globally (`StableWithinIndex`); no double delivery; bounded buffer; terminal emitted only after drain |
| `GatewayToolCalls.tla` | gateway tool call planning/admission/execution | refused calls never execute; bounded concurrency; permit count equals invoking calls; results emitted exactly once |

## Running TLC

Download `tla2tools.jar` (v1.8.0 or later) and, from this directory, run:

```bash
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config AgentLifecycle.cfg AgentLifecycle
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config WsSteering.cfg WsSteering
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config PersistenceLedger.cfg PersistenceLedger
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config OutputItemSlots.cfg OutputItemSlots
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config WsControlBudget.fixed.cfg WsControlBudget
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config IngestionLifecycle.cfg IngestionLifecycle
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config WsConnectionLifecycle.cfg WsConnectionLifecycle
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config RelayDeferred.cfg RelayDeferred
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config GatewayToolCalls.cfg GatewayToolCalls
java -cp /path/to/tla2tools.jar tlc2.TLC -workers 2 -config WsSteering.unprepared.cfg WsSteering
```

Each passing model reports `Model checking completed. No error has been found.`

Four configs are negative checks and intentionally fail:

- `WsControlBudget.cfg` (`SAFETY = FALSE`) reports the `Consistent` violation that corresponds to issue #638.
- `IngestionLifecycle.regression.cfg` (`SANITY = FALSE`) enables `ReopenDone` and `ClearUncertain`, so the
  `NoReopen` and `UncertainMonotonic` transition properties must report a violation.
- `RelayDeferred.regression.cfg` (`ORDER = FALSE`) pops deferred frames out of index order within one release,
  so `ReleaseWindowOrdered` must report a violation.
- `RelayDeferred.same_index.cfg` (`ORDER = TRUE`, `STABLE = FALSE`) swaps two frames that share one output index,
  so `StableWithinIndex` must report a violation.

`WsSteering.unprepared.cfg` (`UnpreparedOnly = TRUE`) is a positive config: it disables successor reservation and
checks under `FairSpec` that the unprepared failure is actually reached and acknowledged (`ReachesUnpreparedFailure`).
Restoring the old contradictory `UNCHANGED outcomeAck` in `FailUnprepared` makes the transition infeasible and this
property fails.
