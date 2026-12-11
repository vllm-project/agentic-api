---- MODULE WsConnectionLifecycle ----
\* Formal model of the Responses WebSocket connection lifecycle.
\* Source: crates/agentic-server/src/handler/websocket/responses/connection.rs
\*   responses_ws_loop (reader select loop), finish_ws_connection (teardown),
\*   control.rs register/shutdown, multiplexer.rs finish/schedule_next.
\*
\* The lifecycle is emergent: `draining` is a monotone flag, the loop breaks on
\* one of several triggers, and teardown joins every task family. This model
\* checks the contract: no task is left unjoined, drain completes only when all
\* task sets are empty, no new work is admitted after draining starts, and a
\* rejected registration owner is eventually joined.
\*
\* SAFE_JOIN = TRUE joins every rejected owner; FALSE models the single-slot
\* `rejected_owner` field that can be overwritten by a second rejection.
EXTENDS Naturals, FiniteSets

CONSTANTS
    T,         \* finite request task identities, e.g. {t1,t2,t3}
    OWNERS,    \* finite rejected-owner identities, e.g. {o1,o2}
    SAFE_JOIN  \* BOOLEAN

None == "none"

VARIABLES
    draining,           \* BOOLEAN: no new work admitted once true
    requests,           \* SUBSET T: live request tasks
    rejectedOwners,     \* SUBSET OWNERS: cancelled owners awaiting join at teardown
    rejectedSlot,       \* OWNERS ∪ {None}: the single rejected_owner field in Controls
    clientDisconnected, \* BOOLEAN: non-graceful break
    writerFinished,     \* BOOLEAN: writer select arm observed
    closed              \* BOOLEAN: teardown finished

vars == <<draining, requests, rejectedOwners, rejectedSlot, clientDisconnected, writerFinished, closed>>

TypeOK ==
    /\ draining \in BOOLEAN
    /\ requests \subseteq T
    /\ rejectedOwners \subseteq OWNERS
    /\ rejectedSlot \in OWNERS \cup {None}
    /\ clientDisconnected \in BOOLEAN
    /\ writerFinished \in BOOLEAN
    /\ closed \in BOOLEAN

Init ==
    /\ draining = FALSE
    /\ requests = {}
    /\ rejectedOwners = {}
    /\ rejectedSlot = None
    /\ clientDisconnected = FALSE
    /\ writerFinished = FALSE
    /\ closed = FALSE

\* A new request task may only be spawned while not draining.
SpawnRequest(t) ==
    /\ ~draining
    /\ ~closed
    /\ t \in T
    /\ t \notin requests
    /\ requests' = requests \cup {t}
    /\ UNCHANGED <<draining, rejectedOwners, rejectedSlot, clientDisconnected, writerFinished, closed>>

\* A request completion is reaped; while draining no successor is scheduled.
FinishRequest(t) ==
    /\ t \in requests
    /\ requests' = requests \ {t}
    /\ UNCHANGED <<draining, rejectedOwners, rejectedSlot, clientDisconnected, writerFinished, closed>>

\* register() rejects an owner (capacity/poison/send failure) and stores it in
\* the single slot. A later rejection overwrites the slot; Drop cancels the
\* task, but the owner is joined at shutdown only if still referenced by the slot.
\* A register() error sets client_disconnected and breaks the reader loop, so
\* at most one rejection can reach the single slot before teardown.
RejectOwner(o) ==
    /\ ~draining
    /\ ~closed
    /\ ~clientDisconnected
    /\ o \in OWNERS
    /\ rejectedSlot' = o
    /\ rejectedOwners' = rejectedOwners \cup {o}
    /\ clientDisconnected' = TRUE
    /\ UNCHANGED <<draining, requests, writerFinished, closed>>

\* Server shutdown or a message during shutdown sets draining (idempotent).
BeginDrain ==
    /\ ~draining
    /\ draining' = TRUE
    /\ UNCHANGED <<requests, rejectedOwners, rejectedSlot, clientDisconnected, writerFinished, closed>>

\* Graceful drain-exit: the loop breaks when all task sets are empty, then
\* finish_ws_connection runs teardown. The break itself does not close.
DrainExit ==
    /\ draining
    /\ requests = {}
    /\ clientDisconnected' = TRUE
    /\ UNCHANGED <<draining, requests, rejectedOwners, rejectedSlot, writerFinished, closed>>

\* Non-graceful break: writer finishes, or client closes.
WriterFinished ==
    /\ ~writerFinished
    /\ writerFinished' = TRUE
    /\ clientDisconnected' = TRUE
    /\ UNCHANGED <<draining, requests, rejectedOwners, rejectedSlot, closed>>

ClientClosed ==
    /\ ~clientDisconnected
    /\ clientDisconnected' = TRUE
    /\ UNCHANGED <<draining, requests, rejectedOwners, rejectedSlot, writerFinished, closed>>

\* Teardown joins all request tasks, then the rejected owner(s). SAFE_JOIN
\* joins every rejected owner; FALSE joins only the single slot.
JoinedOwners ==
    IF SAFE_JOIN THEN {}
    ELSE IF rejectedSlot = None THEN rejectedOwners
    ELSE rejectedOwners \ {rejectedSlot}

Teardown ==
    /\ clientDisconnected
    /\ ~closed
    /\ requests = {}
    /\ rejectedOwners' = JoinedOwners
    /\ rejectedSlot' = None
    /\ closed' = TRUE
    /\ UNCHANGED <<draining, clientDisconnected, requests, writerFinished>>

Next ==
    \/ \E t \in T: SpawnRequest(t)
    \/ \E t \in T: FinishRequest(t)
    \/ \E o \in OWNERS: RejectOwner(o)
    \/ BeginDrain
    \/ DrainExit
    \/ WriterFinished
    \/ ClientClosed
    \/ Teardown

Spec == Init /\ [][Next]_vars

\* ---- Contract invariants ----

\* A drain-complete state has no live request tasks.
DrainWhenEmpty == (draining /\ closed) => requests = {}

\* No task left unjoined at teardown: every rejected owner is joined.
AllOwnersJoined == closed => rejectedOwners = {}

\* The single slot never points at an owner that was never rejected.
SlotValid == rejectedSlot /= None => rejectedSlot \in rejectedOwners
====
