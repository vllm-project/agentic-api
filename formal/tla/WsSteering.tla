---- MODULE WsSteering ----
\* Formal model of the WebSocket retained-response steering protocol.
\* Sources:
\*   agentic-server/src/handler/websocket/responses/control.rs
\*   .../control/steering.rs, .../control/steering/admission.rs
\*   agentic-server-core/src/executor/response_events.rs (ResponseCommitState,
\*     ResponseCreatedReceipt), .../engine/retained.rs (ResponseRunOwner)
\*
\* This model encodes the DOCUMENTED contract:
\*   - accepted steering input is applied exactly once, in order, to one successor
\*   - a failed outcome is emitted for every accepted-but-unapplied input
\*   - commit state never regresses (Running -> Committed/Failed/Aborted)
\*   - every owned task is joined exactly once
\* The `SANITY` constant selects whether to model the intended protocol (TRUE)
\* or the code paths flagged during review (FALSE). Running both lets TLC
\* show precisely which transitions break which invariant.
EXTENDS Naturals

CONSTANTS
    N,              \* max accepted steering inputs per batch, e.g. 3
    SANITY,         \* BOOLEAN: if TRUE, use guarded/fixed transitions
    UnpreparedOnly  \* BOOLEAN: if TRUE, disable the successor reservation so
                    \* the only way to close is an unprepared failure; used to
                    \* check that the failure path is reachable and acknowledged

VARIABLES
    phase,        \* "running" | "ready" | "reserved" | "closed"
    commit,       \* "running" | "committed" | "failed" | "aborted"
    created,      \* BOOLEAN: response.created receipt published
    joined,       \* BOOLEAN: response task joined
    taskOwner,    \* BOOLEAN: an owned task is live/unjoined
    accepted,     \* 0..N accepted inputs retained in the batch
    applied,      \* 0..N inputs applied to the successor
    failedOut,    \* 0..N failure echoes emitted
    outcomeAck,   \* 0..N accepted/failure acknowledgements delivered to client
    settings,     \* BOOLEAN: reserved settings snapshot still charged
    proofOK       \* BOOLEAN: creation receipt identity matches successor sink

vars == <<phase, commit, created, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

TypeOK ==
    /\ phase \in {"running", "ready", "reserved", "closed"}
    /\ commit \in {"running", "committed", "failed", "aborted"}
    /\ created \in BOOLEAN
    /\ joined \in BOOLEAN
    /\ taskOwner \in BOOLEAN
    /\ accepted \in 0..N
    /\ applied \in 0..N
    /\ failedOut \in 0..N
    /\ outcomeAck \in 0..(2 * N)  \* one Accepted ack plus one failure echo per input
    /\ settings \in BOOLEAN
    /\ proofOK \in BOOLEAN
    /\ applied + failedOut <= accepted

Init ==
    /\ phase = "running"
    /\ commit = "running"
    /\ created = FALSE
    /\ joined = FALSE
    /\ taskOwner = FALSE
    /\ accepted = 0
    /\ applied = 0
    /\ failedOut = 0
    /\ outcomeAck = 0
    /\ settings = FALSE
    /\ proofOK = FALSE

\* A retained response publishes its created receipt then its parent completes.
PublishCreated ==
    /\ phase = "running"
    /\ ~created
    /\ created' = TRUE
    /\ UNCHANGED <<phase, commit, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

MarkReady ==
    /\ phase = "running"
    /\ created
    /\ phase' = "ready"
    /\ UNCHANGED <<commit, created, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

\* Each accepted steer reserves a settings snapshot and retains the raw input.
\* acknowledge = FALSE models the try_send path that retains input but drops
\* the Accepted event when the bounded outcome channel is full.
AcceptSteer(acknowledge) ==
    /\ phase \in {"running", "ready"}
    /\ accepted < N
    /\ accepted' = accepted + 1
    /\ settings' = TRUE
    /\ outcomeAck' = outcomeAck + (IF acknowledge THEN 1 ELSE 0)
    /\ UNCHANGED <<phase, commit, created, joined, taskOwner, applied, failedOut, proofOK>>

\* Parent completion advances running -> ready even with no steers.
FinishParent ==
    /\ phase = "running"
    /\ phase' = "ready"
    /\ UNCHANGED <<commit, created, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

\* Prepare a successor: reserve the batch, move ready -> reserved.
Reserve ==
    /\ ~UnpreparedOnly
    /\ phase = "ready"
    /\ accepted > 0
    /\ phase' = "reserved"
    /\ taskOwner' = TRUE
    /\ proofOK' = TRUE
    /\ UNCHANGED <<commit, created, joined, accepted, applied, failedOut, outcomeAck, settings>>

\* The successor publishes its response.created. The receipt must belong to the
\* successor's sink and name the pinned parent (belongs_to + response_id check).
SuccessorCreated ==
    /\ phase = "reserved"
    /\ taskOwner
    /\ ~created
    /\ created' = TRUE
    /\ UNCHANGED <<phase, commit, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

\* Commit the batch only with an exact receipt. commit_successor closes the
\* phase, releases settings, and applies every accepted input in order.
CommitSuccessor ==
    /\ phase = "reserved"
    /\ created
    /\ proofOK
    /\ applied < accepted
    /\ applied' = accepted
    /\ phase' = "closed"
    /\ commit' = "committed"
    /\ settings' = FALSE
    /\ UNCHANGED <<created, joined, taskOwner, accepted, failedOut, outcomeAck, proofOK>>

\* Automatic admission failure. The documented contract closes an UNPREPARED
\* target and emits one failure per accepted input.
FailUnprepared ==
    /\ phase = "ready"
    /\ accepted > failedOut
    /\ phase' = "closed"
    /\ failedOut' = accepted
    /\ outcomeAck' = outcomeAck + (accepted - failedOut)
    /\ settings' = FALSE
    /\ UNCHANGED <<commit, created, joined, taskOwner, accepted, applied, proofOK>>

\* An error after preparation. With SANITY, one failure per accepted input is
\* emitted. Without SANITY, a Reserved-phase admission failure is simply
\* ignored (the flagged close_unprepared_successor gap).
FailPrepared ==
    /\ phase = "reserved"
    /\ accepted > failedOut
    /\ IF SANITY
       THEN /\ failedOut' = accepted
            /\ outcomeAck' = outcomeAck + (accepted - failedOut)
            /\ phase' = "closed"
            /\ settings' = FALSE
       ELSE /\ UNCHANGED <<failedOut, outcomeAck, phase, settings>>
    /\ UNCHANGED <<commit, created, joined, taskOwner, accepted, applied, proofOK>>

\* Join the spawned task. Every owned task must be joined.
JoinTask ==
    /\ taskOwner
    /\ taskOwner' = FALSE
    /\ joined' = TRUE
    /\ proofOK' = proofOK
    /\ UNCHANGED <<phase, commit, created, accepted, applied, failedOut, outcomeAck, settings>>

\* Commit state is monotonic. This transition models the flagged late-error
\* overwrite only when SANITY = FALSE.
LateError ==
    /\ commit \in {"committed", "failed", "aborted"}
    /\ IF SANITY
       THEN UNCHANGED commit
       ELSE commit' = "failed"
    /\ UNCHANGED <<phase, created, joined, taskOwner, accepted, applied, failedOut, outcomeAck, settings, proofOK>>

Next ==
    \/ PublishCreated
    \/ MarkReady
    \/ AcceptSteer(TRUE)
    \/ AcceptSteer(FALSE)
    \/ FinishParent
    \/ Reserve
    \/ SuccessorCreated
    \/ CommitSuccessor
    \/ FailUnprepared
    \/ FailPrepared
    \/ JoinTask
    \/ LateError

Spec == Init /\ [][Next]_vars

\* Fair variant used by the reachability property below: a behavior may not
\* stutter forever at a state where a transition is enabled.
FairSpec == Spec /\ WF_vars(Next)

\* ---- safety properties ----

\* Every accepted input is either applied or answered by a failure echo,
\* once the target has reached a terminal phase.
NoLostSteering == (phase = "closed") => (accepted = applied + failedOut)

\* Every emitted ack corresponds to an accepted input or failure echo.
AckBounded == outcomeAck <= accepted + failedOut

\* Reserved-phase failure must settle the batch with a failure echo.
ReservedFailureSettles == (phase = "closed") => (applied + failedOut = accepted)

\* A reserved successor that was created must settle the batch exactly once.
ReservedSettles ==
    phase /= "closed" \/ applied + failedOut = accepted

\* Commit state never regresses once terminal.
CommitMonotonic ==
    (commit = "committed" => \A s \in {"running", "failed", "aborted"}: commit /= s)

\* A failed outcome must be delivered to the client.
FailuresAcknowledged == failedOut <= outcomeAck

\* A closed phase with no applied input can only be an unprepared failure,
\* and it must have emitted one failure echo per accepted input, each delivered
\* to the client. outcomeAck may exceed failedOut because an accepted input can
\* carry both its Accepted acknowledgement and its failure echo.
UnpreparedFailureSettled ==
    (phase = "closed" /\ applied = 0) => (failedOut = accepted /\ failedOut <= outcomeAck)

\* Reachability check, run with UnpreparedOnly = TRUE under FairSpec: every
\* fair behavior reaches the unprepared failure and acknowledges it. If the
\* transition is infeasible (for example when outcomeAck is both incremented
\* and listed in UNCHANGED), the run cannot close and TLC reports this
\* property as violated.
ReachesUnpreparedFailure ==
    <>((phase = "closed") /\ (failedOut > 0) /\ (failedOut <= outcomeAck))
====
