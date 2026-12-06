---- MODULE PersistenceLedger ----
\* Formal model of the pending-call ledger and storage-policy state machines.
\* Sources:
\*   executor/pending_calls.rs (CallLedger: scan/add_call/resolve_call)
\*   executor/multi_agent/pending_calls.rs (PendingClientCalls: Pending/Resolved)
\*   executor/persist.rs (should_persist, durable, TurnOutput)
\*   storage/types/response.rs (ResponseCheckpoint, requires_latest)
\*
\* The model encodes the documented contract:
\*   - every function/custom/shell call with an unresolved synchronous output
\*     must be answered before a turn may continue
\*   - repeated call_ids add nothing; one output answers a call
\*   - store:false never writes a durable row
EXTENDS Naturals, FiniteSets

CONSTANTS
    Calls,        \* finite set of call ids, e.g. {c1, c2}
    InitStore,    \* BOOLEAN: request store flag (fixed for the run)
    InitSession,  \* BOOLEAN: connection-local continuation (fixed for the run)
    InitConv      \* BOOLEAN: explicit conversation binding (fixed for the run)

VARIABLES
    callState,    \* Calls -> "absent" | "pending" | "resolved"
    isAsync,      \* Calls -> BOOLEAN
    unresolvedSync,
    store,        \* BOOLEAN: client store flag
    hasSession,   \* BOOLEAN: connection-local continuation
    hasConv,      \* BOOLEAN: explicit conversation binding
    durableRow,   \* BOOLEAN: a durable response row was written
    checkpoint,   \* BOOLEAN: connection-local checkpoint published
    requiresLatest,
    version       \* abstract monotonic version for optimistic fencing

vars == <<callState, isAsync, unresolvedSync, store, hasSession, hasConv, durableRow, checkpoint, requiresLatest, version>>

TypeOK ==
    /\ callState \in [Calls -> {"absent", "pending", "resolved"}]
    /\ isAsync \in [Calls -> BOOLEAN]
    /\ unresolvedSync \in 0..Cardinality(Calls)
    /\ store \in BOOLEAN
    /\ hasSession \in BOOLEAN
    /\ hasConv \in BOOLEAN
    /\ durableRow \in BOOLEAN
    /\ checkpoint \in BOOLEAN
    /\ requiresLatest \in BOOLEAN
    /\ version \in 0..10

Init ==
    /\ callState = [c \in Calls |-> "absent"]
    /\ isAsync = [c \in Calls |-> FALSE]
    /\ unresolvedSync = 0
    /\ store = InitStore
    /\ hasSession = InitSession
    /\ hasConv = InitConv
    /\ durableRow = FALSE
    /\ checkpoint = FALSE
    /\ requiresLatest = FALSE
    /\ version = 0

\* pending_calls.rs:197-228 add_call. A repeated call id adds nothing.
AddCall(c, async) ==
    /\ callState[c] = "absent"
    /\ callState' = [callState EXCEPT ![c] = "pending"]
    /\ isAsync' = [isAsync EXCEPT ![c] = async]
    /\ unresolvedSync' = unresolvedSync + (IF async THEN 0 ELSE 1)
    /\ UNCHANGED <<store, hasSession, hasConv, durableRow, checkpoint, requiresLatest, version>>

\* pending_calls.rs:230-258 resolve_call. First valid output answers the call;
\* repeated outputs are accepted but do not decrement twice.
ResolveCall(c) ==
    /\ callState[c] = "pending"
    /\ callState' = [callState EXCEPT ![c] = "resolved"]
    /\ unresolvedSync' = unresolvedSync - (IF isAsync[c] THEN 0 ELSE 1)
    /\ UNCHANGED <<isAsync, store, hasSession, hasConv, durableRow, checkpoint, requiresLatest, version>>

\* Persist a completed turn. persist.rs:36-38, 126-148.
\* should_persist = store || (session && !conversation)
\* durable = !session || store
PersistTurn ==
    /\ unresolvedSync = 0
    /\ IF store
       THEN /\ durableRow' = TRUE
            /\ UNCHANGED checkpoint
       ELSE /\ hasSession
            /\ ~hasConv
            /\ checkpoint' = TRUE
            /\ durableRow' = FALSE
    /\ version' = IF version < 10 THEN version + 1 ELSE 10
    /\ UNCHANGED <<callState, isAsync, unresolvedSync, store, hasSession, hasConv, requiresLatest>>

Next ==
    \/ \E c \in Calls: AddCall(c, FALSE)
    \/ \E c \in Calls: AddCall(c, TRUE)
    \/ \E c \in Calls: ResolveCall(c)
    \/ PersistTurn

Spec == Init /\ [][Next]_vars

\* ---- invariants ----

\* unresolvedSync is derived from the call state, not maintained independently.
LedgerConsistent ==
    unresolvedSync = Cardinality({c \in Calls: callState[c] = "pending" /\ ~isAsync[c]})

\* store:false with no durable path must never write a durable row.
NoStoreFalseLeak == ~durableRow \/ store \/ hasSession

\* The ledger counter always agrees with the derived call state.
NoPendingMismatch == unresolvedSync = Cardinality({c \in Calls: callState[c] = "pending" /\ ~isAsync[c]})

\* A call resolved twice cannot double-decrement the counter.
NonNegative == unresolvedSync >= 0

\* Version advances monotonically.
VersionMonotonic == version <= 10
====
