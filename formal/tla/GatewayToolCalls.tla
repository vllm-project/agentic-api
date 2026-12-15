---- MODULE GatewayToolCalls ----
\* Formal model of the gateway tool call lifecycle in agentic-server-core.
\* Source: executor/gateway.rs (GatewayCallPlan, run_one, resolve_call),
\*   executor/gateway/admission.rs (BuiltInToolCallBudget),
\*   executor/gateway/lifecycle.rs (drive_in_order), tool/registry.rs (dispatch).
\*
\* A call moves: absent -> planned -> (refused | announced) -> invoking ->
\* done|failed -> events emitted. Refused calls are never invoked. Each planned
\* call produces exactly one result; results are drained even after an early
\* error. Concurrency is bounded by a finite permit budget.
EXTENDS Naturals, FiniteSets

CONSTANTS
    C,        \* finite call identities, e.g. {c1,c2,c3}
    MAXCONC   \* concurrency limit, e.g. 2

VARIABLES
    callState,  \* C -> "absent" | "planned" | "refused" | "announced" | "invoking" | "done" | "failed" | "emitted"
    permits,    \* 0..MAXCONC: currently running calls
    results,    \* SUBSET C: calls whose result has been recorded
    emitted,    \* SUBSET C: calls whose completion events were emitted
    refusedSet  \* SUBSET C: calls that were refused at admission

vars == <<callState, permits, results, emitted, refusedSet>>

TypeOK ==
    /\ callState \in [C -> {"absent", "planned", "refused", "announced", "invoking", "done", "failed", "emitted"}]
    /\ permits \in 0..MAXCONC
    /\ results \subseteq C
    /\ emitted \subseteq C
    /\ refusedSet \subseteq C

Init ==
    /\ callState = [c \in C |-> "absent"]
    /\ permits = 0
    /\ results = {}
    /\ emitted = {}
    /\ refusedSet = {}

\* route: only gateway-owned tools become planned calls.
PlanCall(c) ==
    /\ callState[c] = "absent"
    /\ callState' = [callState EXCEPT ![c] = "planned"]
    /\ UNCHANGED <<permits, results, emitted, refusedSet>>

\* admit: at the limit a call is refused and never invoked.
RefuseCall(c) ==
    /\ callState[c] = "planned"
    /\ callState' = [callState EXCEPT ![c] = "refused"]
    /\ results' = results \cup {c}
    /\ refusedSet' = refusedSet \cup {c}
    /\ UNCHANGED <<permits, emitted>>

\* announce: emit started events before execution.
Announce(c) ==
    /\ callState[c] = "planned"
    /\ callState' = [callState EXCEPT ![c] = "announced"]
    /\ UNCHANGED <<permits, results, emitted, refusedSet>>

\* invoke: acquire a permit; bounded concurrency.
Invoke(c) ==
    /\ callState[c] = "announced"
    /\ permits < MAXCONC
    /\ callState' = [callState EXCEPT ![c] = "invoking"]
    /\ permits' = permits + 1
    /\ UNCHANGED <<results, emitted, refusedSet>>

\* result: one result per call; release permit.
Succeed(c) ==
    /\ callState[c] = "invoking"
    /\ callState' = [callState EXCEPT ![c] = "done"]
    /\ permits' = permits - 1
    /\ results' = results \cup {c}
    /\ UNCHANGED <<emitted, refusedSet>>

FailCall(c) ==
    /\ callState[c] = "invoking"
    /\ callState' = [callState EXCEPT ![c] = "failed"]
    /\ permits' = permits - 1
    /\ results' = results \cup {c}
    /\ UNCHANGED <<emitted, refusedSet>>

\* completion events emitted exactly once per call with a result.
EmitCompletion(c) ==
    /\ callState[c] \in {"done", "failed", "refused"}
    /\ c \in results
    /\ c \notin emitted
    /\ callState' = [callState EXCEPT ![c] = "emitted"]
    /\ emitted' = emitted \cup {c}
    /\ UNCHANGED <<permits, results, refusedSet>>

Next ==
    \/ \E c \in C: PlanCall(c)
    \/ \E c \in C: RefuseCall(c)
    \/ \E c \in C: Announce(c)
    \/ \E c \in C: Invoke(c)
    \/ \E c \in C: Succeed(c)
    \/ \E c \in C: FailCall(c)
    \/ \E c \in C: EmitCompletion(c)

Spec == Init /\ [][Next]_vars

\* ---- Contract invariants ----

\* A refused call is never invoked: it cannot reach invoking/done/failed.
\* Track this with a marker set that records which calls were refused.
\* A refused call never executes; it may still emit a visible refusal event.
RefusedNeverInvoked == \A c \in C:
    c \in refusedSet => callState[c] \notin {"invoking", "done", "failed"}

\* Concurrency is bounded.
BoundedConcurrency == permits <= MAXCONC

\* A permit is held exactly while a call is invoking.
PermitConsistent == permits = Cardinality({c \in C: callState[c] = "invoking"})

\* Emission requires a recorded result.
EmittedHasResult == emitted \subseteq results

\* Every non-refused planned call that reached a terminal state has a result.
TerminalHasResult == \A c \in C:
    callState[c] \in {"done", "failed", "emitted"} => c \in results
====
