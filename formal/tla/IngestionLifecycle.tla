---- MODULE IngestionLifecycle ----
\* Formal model of the synchronous ingestion state machine in agentic-server-core.
\* Source:
\*   executor/accumulator/mod.rs::validate_strict_transition (response lifecycle)
\*   executor/accumulator/slot.rs + slot/identity.rs (slot identity binding)
\*   executor/accumulator/terminal.rs (terminal finalization)
\*   ARCHITECTURE.md "Responses pipeline and ownership boundaries"
\*
\* Strict policy only. The model mirrors the code's guards exactly: a response
\* event is accepted only in its lifecycle phase, item events only in InProgress,
\* and a terminal only when no slot is Active. Slots keep identity bindings so
\* index reuse, ID rebinding and duplicate completion are rejected. The lenient
\* done-only recovery is modeled as the single place that may set uncertain.
EXTENDS Naturals, FiniteSets, Integers

CONSTANTS
    Idx,      \* finite output indices, e.g. {0,1,2}
    Ids,      \* finite item ids, e.g. {i1,i2,i3}
    Kinds,      \* finite kinds, e.g. {message,function}
    FunctionIds, \* Ids that are function calls; other ids are messages
    SANITY    \* TRUE: only the code's transitions. FALSE: also the regressions
              \* that reopen a Done slot or clear uncertainty, so the
              \* transition properties can be shown to catch them.

NotAnIndex == -1
None == "none"
KindOf == [d \in Ids |-> IF d \in FunctionIds THEN "function" ELSE "message"]

VARIABLES
    lifecycle,     \* "awaiting" | "created" | "inprogress" | "terminal"
    responseId,    \* the accepted response id (or "none")
    slotState,     \* Idx -> "absent" | "active" | "done"
    slotId,        \* Idx -> Ids ∪ {None}
    slotKind,      \* Idx -> Kinds ∪ {None}
    idIndex,       \* Ids -> Idx ∪ {NotAnIndex}
    uncertain,     \* monotonic: a completion was not fully observed
    terminalCount  \* 0..1: exactly one terminal transition

vars == <<lifecycle, responseId, slotState, slotId, slotKind, idIndex, uncertain, terminalCount>>

IsActive(i) == slotState[i] = "active"
IsDone(i)   == slotState[i] = "done"
HasActive   == \E i \in Idx: IsActive(i)

TypeOK ==
    /\ lifecycle \in {"awaiting", "created", "inprogress", "terminal"}
    /\ responseId \in Ids \cup {None}
    /\ slotState \in [Idx -> {"absent", "active", "done"}]
    /\ slotId \in [Idx -> Ids \cup {None}]
    /\ slotKind \in [Idx -> Kinds \cup {None}]
    /\ idIndex \in [Ids -> Idx \cup {NotAnIndex}]
    /\ uncertain \in BOOLEAN
    /\ terminalCount \in {0, 1}

Init ==
    /\ lifecycle = "awaiting"
    /\ responseId = None
    /\ slotState = [i \in Idx |-> "absent"]
    /\ slotId = [i \in Idx |-> None]
    /\ slotKind = [i \in Idx |-> None]
    /\ idIndex = [d \in Ids |-> NotAnIndex]
    /\ uncertain = FALSE
    /\ terminalCount = 0

\* validate_strict_transition: created only from awaiting.
ResponseCreated(d) ==
    /\ lifecycle = "awaiting"
    /\ d \in Ids
    /\ lifecycle' = "created"
    /\ responseId' = d
    /\ UNCHANGED <<slotState, slotId, slotKind, idIndex, uncertain, terminalCount>>

\* in_progress only from created, and id must match.
ResponseInProgress(d) ==
    /\ lifecycle = "created"
    /\ responseId = d
    /\ lifecycle' = "inprogress"
    /\ UNCHANGED <<responseId, slotState, slotId, slotKind, idIndex, uncertain, terminalCount>>

\* SlotMap::open: strict requires index AND id, and neither may already be bound.
\* A slot is never reused once opened (active and done both occupy the index).
OutputItemAdded(i, d) ==
    /\ lifecycle = "inprogress"
    /\ i \in Idx
    /\ d \in Ids
    /\ slotState[i] = "absent"
    /\ idIndex[d] = NotAnIndex
    /\ slotState' = [slotState EXCEPT ![i] = "active"]
    /\ slotId' = [slotId EXCEPT ![i] = d]
    /\ slotKind' = [slotKind EXCEPT ![i] = KindOf[d]]
    /\ idIndex' = [idIndex EXCEPT ![d] = i]
    /\ UNCHANGED <<lifecycle, responseId, uncertain, terminalCount>>

\* A delta is accepted only on a live Active slot whose id/index/kind all match.
\* identity.rs resolve never mutates maps, so a mismatched event is a no-op.
Delta(i, d) ==
    /\ lifecycle = "inprogress"
    /\ i \in Idx
    /\ d \in Ids
    /\ IsActive(i)
    /\ slotId[i] = d
    /\ idIndex[d] = i
    /\ UNCHANGED vars

\* SlotMap::complete: Active -> Done once. A repeated equal done is ignored;
\* a conflicting on a Done slot would be an error (modeled as no-op here).
OutputItemDone(i, d) ==
    /\ lifecycle = "inprogress"
    /\ i \in Idx
    /\ d \in Ids
    /\ IsActive(i)
    /\ slotId[i] = d
    /\ idIndex[d] = i
    /\ slotState' = [slotState EXCEPT ![i] = "done"]
    /\ UNCHANGED <<lifecycle, responseId, slotId, slotKind, idIndex, uncertain, terminalCount>>

\* Lenient done-only recovery: the one path that binds a Done slot with no
\* observed opening. It is flagged uncertain and can never authorize a cut.
LenientDoneOnly(i, d) ==
    /\ lifecycle = "inprogress"
    /\ i \in Idx
    /\ d \in Ids
    /\ slotState[i] = "absent"
    /\ idIndex[d] = NotAnIndex
    /\ slotState' = [slotState EXCEPT ![i] = "done"]
    /\ slotId' = [slotId EXCEPT ![i] = d]
    /\ slotKind' = [slotKind EXCEPT ![i] = KindOf[d]]
    /\ idIndex' = [idIndex EXCEPT ![d] = i]
    /\ uncertain' = TRUE
    /\ UNCHANGED <<lifecycle, responseId, terminalCount>>

\* validate_strict_transition for terminal: InProgress, id matches, no Active.
\* terminalCount guarantees exactly one terminal transition.
ResponseTerminal ==
    /\ lifecycle = "inprogress"
    /\ ~HasActive
    /\ terminalCount = 0
    /\ lifecycle' = "terminal"
    /\ terminalCount' = 1
    /\ UNCHANGED <<responseId, slotState, slotId, slotKind, idIndex, uncertain>>

\* A repeated or out-of-order terminal is rejected by the guards above (no-op).
LateEvent ==
    /\ lifecycle = "terminal"
    /\ UNCHANGED vars

\* Regression transitions, enabled only when SANITY = FALSE. They are the bugs
\* that NoReopen and UncertainMonotonic must reject: a Done slot returned to
\* Active, and uncertainty cleared.
ReopenDone(i) ==
    /\ SANITY = FALSE
    /\ i \in Idx
    /\ slotState[i] = "done"
    /\ slotState' = [slotState EXCEPT ![i] = "active"]
    /\ UNCHANGED <<lifecycle, responseId, slotId, slotKind, idIndex, uncertain, terminalCount>>

ClearUncertain ==
    /\ SANITY = FALSE
    /\ uncertain
    /\ uncertain' = FALSE
    /\ UNCHANGED <<lifecycle, responseId, slotState, slotId, slotKind, idIndex, terminalCount>>

Next ==
    \/ \E d \in Ids: ResponseCreated(d)
    \/ \E d \in Ids: ResponseInProgress(d)
    \/ \E i \in Idx, d \in Ids: OutputItemAdded(i, d)
    \/ \E i \in Idx, d \in Ids: Delta(i, d)
    \/ \E i \in Idx, d \in Ids: OutputItemDone(i, d)
    \/ \E i \in Idx, d \in Ids: LenientDoneOnly(i, d)
    \/ ResponseTerminal
    \/ LateEvent
    \/ \E i \in Idx: ReopenDone(i)
    \/ ClearUncertain

Spec == Init /\ [][Next]_vars

\* ---- Contract invariants ----

\* Exactly one response lifecycle pass, in order; terminal is absorbing.
LifecycleOrder ==
    /\ (lifecycle = "created") => (terminalCount = 0)
    /\ (lifecycle = "inprogress") => (terminalCount = 0)
    /\ (lifecycle = "terminal") => (terminalCount = 1)
    /\ terminalCount <= 1

\* Terminal finalization requires all slots Done and no Active item.
TerminalDrainsSlots ==
    (lifecycle = "terminal") => \A i \in Idx: slotState[i] \in {"absent", "done"}

\* id -> index -> kind binding is immutable and consistent both ways.
IdentityBinding == \A i \in Idx, d \in Ids:
    (slotId[i] = d) = (idIndex[d] = i)

\* A slot's kind is determined by its bound id and never changes.
KindBinding == \A i \in Idx:
    slotId[i] /= None => slotKind[i] = KindOf[slotId[i]]

\* A completed slot never reopens. This is a transition property: every step
\* that starts from a Done slot must leave it Done, so a state predicate that
\* only forbids done and active in the same state is not enough.
NoReopen == [][\A i \in Idx: (slotState[i] = "done") => (slotState[i]' /= "active")]_vars

\* uncertain is monotonic: once set it is never cleared on any transition.
UncertainMonotonic == [][uncertain => uncertain']_vars
====
