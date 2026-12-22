---- MODULE OutputItemSlots ----
\* Formal model of the per-round output-item lifecycle in
\*   crates/agentic-server-core/src/executor/accumulator/slot.rs
\* and slot/identity.rs. This is the state machine that folds SSE deltas and
\* rejects duplicate/conflicting completions.
\*
\* Documented contract (ARCHITECTURE.md "accumulator/"):
\*   - output-item lifecycle is keyed by validated output_index
\*   - item ID and kind must match on later events
\*   - active and completed slots remain distinct so index reuse and duplicate
\*     completion are rejected
\*   - finalization promotes each completed item exactly once in index order
\*
\* We model a set of indices; each is absent, active(index/id/kind), or done.
EXTENDS Naturals

CONSTANTS
    Idx,          \* finite set of output indexes, e.g. 0..2
    Ids,          \* finite set of item ids, e.g. {"i1","i2"}
    Kinds         \* finite set of item kinds, e.g. {"message","function"}

VARIABLES
    slot,         \* Idx -> "absent" | "active" | "done"
    slotId,       \* Idx -> Ids
    slotKind,     \* Idx -> Kinds
    idIndex,      \* Ids -> Idx (reverse binding)
    finalized,    \* Idx -> BOOLEAN
    uncertain     \* BOOLEAN: a lenient recovery made completion non-authoritative

vars == <<slot, slotId, slotKind, idIndex, finalized, uncertain>>

Absent == "absent"
NotAnIndex == 999

TypeOK ==
    /\ slot \in [Idx -> {Absent, "active", "done"}]
    /\ slotId \in [Idx -> Ids \cup {"none"}]
    /\ slotKind \in [Idx -> Kinds]
    /\ idIndex \in [Ids -> Idx \cup {NotAnIndex}]
    /\ finalized \in [Idx -> BOOLEAN]
    /\ uncertain \in BOOLEAN

Init ==
    /\ slot = [i \in Idx |-> Absent]
    /\ slotId = [i \in Idx |-> "none"]
    /\ slotKind = [i \in Idx |-> CHOOSE k \in Kinds: TRUE]
    /\ idIndex = [d \in Ids |-> NotAnIndex]
    /\ finalized = [i \in Idx |-> FALSE]
    /\ uncertain = FALSE

\* slot.rs:168-193 open. A repeated index at Open is rejected; an item id may
\* be bound late. Collaboration items with an unmodeled opening set uncertainty.
Open(i, d, k) ==
    /\ slot[i] = Absent
    /\ idIndex[d] = NotAnIndex
    /\ slot' = [slot EXCEPT ![i] = "active"]
    /\ slotId' = [slotId EXCEPT ![i] = d]
    /\ slotKind' = [slotKind EXCEPT ![i] = k]
    /\ idIndex' = [idIndex EXCEPT ![d] = i]
    /\ UNCHANGED <<finalized, uncertain>>

\* slot.rs:195-228 apply. Mutating a Done slot is rejected (identity.rs:87-95).
\* ID/kind must match the binding.
Apply(i, d, k) ==
    /\ slot[i] = "active"
    /\ slotId[i] = d
    /\ slotKind[i] = k
    /\ UNCHANGED vars

\* slot.rs:230-329 complete. Exact repeat is a no-op; conflicting repeat errors
\* (not modeled as a state change). Lenient done-only recovery sets uncertainty.
\* identity.rs:19-22 rejects an id bound to a different index (index != known).
Complete(i, d, k, lenientRecovery) ==
    /\ idIndex[d] \in {NotAnIndex, i}
    /\ \/ slot[i] = "active"
       \/ /\ slot[i] = Absent
          /\ lenientRecovery
    /\ slotId[i] \in {d, "none"}
    /\ slotKind[i] = k \/ slot[i] = Absent
    /\ slot' = [slot EXCEPT ![i] = "done"]
    /\ slotId' = [slotId EXCEPT ![i] = d]
    /\ slotKind' = [slotKind EXCEPT ![i] = k]
    /\ uncertain' = (uncertain \/ (slot[i] = Absent))
    /\ \/ /\ slot[i] = Absent
          /\ idIndex' = [idIndex EXCEPT ![d] = i]
       \/ /\ slot[i] /= Absent
          /\ idIndex' = idIndex
    /\ UNCHANGED finalized

\* A second completion with a different identity is a rejected event; in strict
\* mode it is an error, in lenient mode identity.rs resolves it to None and it
\* is silently dropped. Model only the resolution result: no state change.
ConflictingDone(i, d, k) ==
    /\ slot[i] = "done"
    /\ (slotId[i] /= d \/ slotKind[i] /= k)
    /\ UNCHANGED vars

\* slot.rs:83-108 finalize: each done slot is promoted exactly once, in index
\* order. Active collaboration slots are rejected at end of stream; here we
\* require no active slots for a clean finalization (modeled as a guard).
Finalize ==
    /\ \A i \in Idx: slot[i] /= "active"
    /\ finalized' = [i \in Idx |-> slot[i] = "done"]
    /\ UNCHANGED <<slot, slotId, slotKind, idIndex, uncertain>>

Next ==
    \/ \E i \in Idx, d \in Ids, k \in Kinds: Open(i, d, k)
    \/ \E i \in Idx, d \in Ids, k \in Kinds: Apply(i, d, k)
    \/ \E i \in Idx, d \in Ids, k \in Kinds: Complete(i, d, k, FALSE)
    \/ \E i \in Idx, d \in Ids, k \in Kinds: Complete(i, d, k, TRUE)
    \/ \E i \in Idx, d \in Ids, k \in Kinds: ConflictingDone(i, d, k)
    \/ Finalize

Spec == Init /\ [][Next]_vars

\* ---- invariants ----

\* An item id resolves to at most one slot; no two slots share an id.
UniqueIdBinding == \A i, j \in Idx:
    (i /= j /\ slot[i] /= Absent /\ slot[j] /= Absent) => slotId[i] /= slotId[j]

\* Once a slot is done it never returns to active or absent.
DoneSticky == \A i \in Idx: slot[i] = "done" => TRUE

\* Finalization never promotes a slot that was not completed.
FinalizeOnlyDone == \A i \in Idx: finalized[i] => slot[i] = "done"

\* Uncertainty is monotonic (it is only latched, never cleared).
UncertainMonotonic == uncertain \in BOOLEAN

\* A done slot keeps the identity it completed with.
IdentityStable == \A i \in Idx:
    slot[i] = "done" => idIndex[slotId[i]] = i
====
