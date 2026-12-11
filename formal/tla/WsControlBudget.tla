---- MODULE WsControlBudget ----
\* Formal model of Controls.bytes accounting in the WebSocket responses handler.
\* Source: crates/agentic-server/src/handler/websocket/responses/control.rs
\*   dispatch: self.bytes += bytes; record reservation in control_bytes[task_id]
\*   finish(Ok/Err): remove reservation and refund self.bytes
\* T is a finite set of task identities (JoinSet ids); each task reserves one
\* unit of `used`. SAFETY = FALSE models the pre-fix code, whose JoinError
\* branch did NOT refund; SAFETY = TRUE models the post-fix code.
EXTENDS Naturals, FiniteSets

CONSTANTS
    T,        \* finite set of task identities, e.g. {t1, t2, t3}
    SAFETY    \* BOOLEAN

VARIABLES
    used,     \* current reserved bytes (count of live tasks)
    live      \* SUBSET T: identities with an outstanding reservation

vars == <<used, live>>

TypeOK == used \in 0..Cardinality(T) /\ live \subseteq T

Init == /\ used = 0 /\ live = {}

Dispatch(t) ==
    /\ t \in T
    /\ t \notin live
    /\ used < Cardinality(T)
    /\ used' = used + 1
    /\ live' = live \cup {t}

FinishOk(t) ==
    /\ t \in live
    /\ used >= 1
    /\ used' = used - 1
    /\ live' = live \ {t}

\* A panicking control task returns Err(JoinError). With SAFETY the reservation
\* is still refunded; without it the code logs and leaves `used` unchanged.
FinishPanic(t) ==
    /\ t \in live
    /\ IF SAFETY
       THEN /\ used >= 1
            /\ used' = used - 1
            /\ live' = live \ {t}
       ELSE /\ used' = used
            /\ live' = live \ {t}

Next ==
    \/ \E t \in T: Dispatch(t)
    \/ \E t \in T: FinishOk(t)
    \/ \E t \in T: FinishPanic(t)

Spec == Init /\ [][Next]_vars

\* The reserved byte count must match the outstanding reservations.
Consistent == used = Cardinality(live)

NonNegative == used >= 0
====
