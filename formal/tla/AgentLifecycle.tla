---- MODULE AgentLifecycle ----
\* Formal model of the multi-agent turn lifecycle in agentic-server-core:
\*   types/agent_tree.rs::AgentState/AgentPhase
\*   executor/multi_agent/registry.rs (settle_turn, followup_task, set_phase)
\*   executor/engine/multi_agent/rounds.rs (complete_round)
\*
\* The transition relation mirrors the code AS WRITTEN, including:
\*   - followup_task on an ACTIVE target keeps the SAME AgentTurnId
\*   - soft interrupt is a HashSet marker; it does not cancel the round
\*   - complete_round publishes history/calls/items BEFORE checking interrupt
\* The invariants come from the documented contract in ARCHITECTURE.md
\* ("settles with exactly one parent notification", "interruption takes
\* effect at the current round boundary").
EXTENDS Naturals

CONSTANTS
    A,            \* finite set of agents, e.g. {a1, a2}
    MaxTurn,      \* largest turn generation, e.g. 2
    MaxMail       \* mailbox capacity, e.g. 2

VARIABLES
    state,            \* agent: "runnable" | "inferring" | "waitmail" |
                      \*        "waitclient" | "idle" | "interrupted" | "failed"
    turn,             \* agent -> 0..MaxTurn
    generation,       \* agent -> 0..MaxTurn (compaction generation fence)
    mailbox,          \* agent -> 0..MaxMail
    interrupted,      \* SUBSET A: deferred soft interrupt marker
    live,             \* SUBSET A: a round task is unjoined
    settled,          \* SUBSET A \X (0..MaxTurn) already settled
    published,        \* agent -> 0..10: public items emitted across turns
    publishedAfterIrq \* agent -> BOOLEAN: item published after interrupt accepted

vars == <<state, turn, generation, mailbox, interrupted, live, settled, published, publishedAfterIrq>>

TurnSet == 0..MaxTurn
MailSet == 0..MaxMail
ActiveSet == {"runnable", "inferring", "waitmail", "waitclient"}
Active(s) == s \in ActiveSet
IsActive(a) == Active(state[a])
TurnKey(a) == <<a, turn[a]>>
\* Turn IDs are monotonic u64 in the implementation; they are never reused.
\* Model that by bumping without saturation and disabling the bump at the bound,
\* rather than saturating (which would falsely reuse the boundary turn ID).
Bump(t) == t + 1
BumpGen(t) == IF t = MaxTurn THEN t ELSE t + 1
CanBump(a) == turn[a] < MaxTurn

TypeOK ==
    /\ state \in [A -> {"runnable", "inferring", "waitmail", "waitclient", "idle", "interrupted", "failed"}]
    /\ turn \in [A -> TurnSet]
    /\ generation \in [A -> TurnSet]
    /\ mailbox \in [A -> MailSet]
    /\ interrupted \subseteq A
    /\ live \subseteq A
    /\ settled \subseteq A \X TurnSet
    /\ published \in [A -> 0..10]
    /\ publishedAfterIrq \in [A -> BOOLEAN]

Init ==
    /\ state = [a \in A |-> "idle"]
    /\ turn = [a \in A |-> 0]
    /\ generation = [a \in A |-> 0]
    /\ mailbox = [a \in A |-> 0]
    /\ interrupted = {}
    /\ live = {}
    /\ settled = {}
    /\ published = [a \in A |-> 0]
    /\ publishedAfterIrq = [a \in A |-> FALSE]

\* registry.rs:199-210 resume_idle / :182-195 resume_root -> fresh turn
ResumeIdle(a) ==
    /\ state[a] = "idle"
    /\ CanBump(a)
    /\ turn' = [turn EXCEPT ![a] = Bump(turn[a])]
    /\ state' = [state EXCEPT ![a] = "runnable"]
    /\ generation' = [generation EXCEPT ![a] = BumpGen(generation[a])]
    /\ UNCHANGED <<mailbox, interrupted, live, settled, published, publishedAfterIrq>>

\* registry.rs:296-323 followup_task. An ACTIVE recipient keeps its turn ID.
\* This is the load-bearing detail: the turn fence does not distinguish a
\* follow-up activation from the activation whose round is still live.
FollowupActive(a) ==
    /\ IsActive(a)
    /\ mailbox[a] < MaxMail
    /\ mailbox' = [mailbox EXCEPT ![a] = mailbox[a] + 1]
    /\ state' = [state EXCEPT ![a] = IF state[a] = "waitmail" THEN "runnable" ELSE state[a]]
    /\ UNCHANGED <<turn, generation, interrupted, live, settled, published, publishedAfterIrq>>

\* registry.rs:348-357 set_phase; WaitingForMailbox with queued mail is coerced
\* back to Runnable (the lost-wakeup guard).
SetWaitMail(a) ==
    /\ IsActive(a)
    /\ state' = [state EXCEPT ![a] = IF mailbox[a] > 0 THEN "runnable" ELSE "waitmail"]
    /\ UNCHANGED <<turn, generation, mailbox, interrupted, live, settled, published, publishedAfterIrq>>

\* registry.rs:379-405 settle_turn. Guarded only by active(turn); writes a
\* terminal state and notifies the parent exactly once per turn key.
Settle(a, result) ==
    /\ IsActive(a)
    /\ mailbox[a] = 0  \* wrapper drains a queued follow-up via ResumeQueuedTask
    /\ TurnKey(a) \notin settled
    /\ state' = [state EXCEPT ![a] = result]
    /\ settled' = settled \cup {TurnKey(a)}
    /\ live' = live \ {a}
    /\ interrupted' = interrupted \ {a}
    /\ UNCHANGED <<turn, generation, mailbox, published, publishedAfterIrq>>

\* engine/multi_agent/actions.rs:224-230 interrupt_agent with a live task:
\* mark only; generation bump; no abort, no settle, no state change.
InterruptLive(a) ==
    /\ a \in live
    /\ IsActive(a)
    /\ interrupted' = interrupted \cup {a}
    /\ generation' = [generation EXCEPT ![a] = BumpGen(generation[a])]
    /\ UNCHANGED <<state, turn, mailbox, live, settled, published, publishedAfterIrq>>

\* engine/multi_agent/rounds.rs:271-323 complete_round, in code order:
\*   (1) history replacement + generation bump
\*   (2) register client calls
\*   (3) publish public output items
\*   (4) finish source projection
\*   (5) only NOW check the interrupted marker
RoundComplete(a) ==
    /\ a \in live
    /\ IsActive(a)
    \* A follow-up round that keeps the agent active must hand off to a FRESH
    \* turn ID. At the finite bound no fresh ID exists, so disable the handoff
    \* rather than falsely reusing the boundary ID (u64 never reuses in code).
    /\ mailbox[a] = 0 \/ a \in interrupted \/ CanBump(a)
    /\ generation' = [generation EXCEPT ![a] = BumpGen(generation[a])]
    /\ published' = [published EXCEPT ![a] = published[a] + 1]
    /\ publishedAfterIrq' = [publishedAfterIrq EXCEPT ![a] = publishedAfterIrq[a] \/ a \in interrupted]
    /\ IF a \in interrupted
       THEN /\ state' = [state EXCEPT ![a] = "interrupted"]
            /\ settled' = settled \cup {TurnKey(a)}
            /\ live' = live \ {a}
            /\ interrupted' = interrupted \ {a}
       ELSE /\ state' = [state EXCEPT ![a] = IF mailbox[a] > 0 THEN "runnable" ELSE "idle"]
            /\ settled' = settled \cup {TurnKey(a)}
            /\ live' = live \ {a}
            /\ interrupted' = interrupted
    /\ turn' = [turn EXCEPT ![a] = IF mailbox[a] > 0 /\ CanBump(a) THEN Bump(turn[a]) ELSE turn[a]]
    /\ UNCHANGED mailbox

\* engine/multi_agent/rounds.rs:79-99 schedule -> spawn a round task.
SpawnRound(a) ==
    /\ state[a] = "runnable"
    /\ a \notin live
    /\ live' = live \cup {a}
    /\ state' = [state EXCEPT ![a] = "inferring"]
    /\ UNCHANGED <<turn, generation, mailbox, interrupted, settled, published, publishedAfterIrq>>

\* delivery.rs:130-136 settle_turn wrapper: after settling, a queued task
\* resumes the agent with a FRESH turn ID. This is what keeps a follow-up
\* activation from being settled by the activation it superseded.
ResumeQueuedTask(a) ==
    /\ state[a] \notin ActiveSet
    /\ mailbox[a] > 0
    /\ CanBump(a)
    /\ \E t \in TurnSet: <<a, t>> \in settled
    /\ turn' = [turn EXCEPT ![a] = Bump(turn[a])]
    /\ state' = [state EXCEPT ![a] = "runnable"]
    /\ generation' = [generation EXCEPT ![a] = BumpGen(generation[a])]
    /\ UNCHANGED <<mailbox, interrupted, live, settled, published, publishedAfterIrq>>

\* A client output for a call owned by an interrupted/superseded turn is still
\* accepted (pending_calls.rs:136-139) and can resume a new activation.
AcceptLateOutput(a) ==
    /\ state[a] \in {"idle", "interrupted"}
    /\ CanBump(a)
    /\ state' = [state EXCEPT ![a] = "runnable"]
    /\ turn' = [turn EXCEPT ![a] = Bump(turn[a])]
    /\ generation' = [generation EXCEPT ![a] = BumpGen(generation[a])]
    /\ UNCHANGED <<mailbox, interrupted, live, settled, published, publishedAfterIrq>>

Next ==
    \/ \E a \in A: ResumeIdle(a)
    \/ \E a \in A: FollowupActive(a)
    \/ \E a \in A: SetWaitMail(a)
    \/ \E a \in A: Settle(a, "idle")
    \/ \E a \in A: InterruptLive(a)
    \/ \E a \in A: RoundComplete(a)
    \/ \E a \in A: SpawnRound(a)
    \/ \E a \in A: ResumeQueuedTask(a)
    \/ \E a \in A: AcceptLateOutput(a)

Spec == Init /\ [][Next]_vars

\* ---- Candidate invariants from the documented contracts ----

\* registry.rs doc: "settle_turn ... notify its parent exactly once".
\* A turn key must never be settled twice.
SettlesOnce == \A a \in A: \A t \in TurnSet:
    (<<a, t>> \in settled) => (state[a] \notin ActiveSet \/ turn[a] /= t)

\* A follow-up activation must not be settled by the completion of the
\* activation it superseded; the same turn ID is the suspected hole.
FollowupFence == \A a \in A:
    ~(mailbox[a] > 0 /\ state[a] = "idle" /\ turn[a] \in {t \in TurnSet: <<a, t>> \in settled})

\* Interruption takes effect at the round boundary: no public item may be
\* published after the interrupt marker was accepted for that round.
\* A soft interrupt settles the in-flight turn as interrupted, never finished.
InterruptBoundary == \A a \in A:
    ~publishedAfterIrq[a] \/ state[a] = "interrupted"

\* A completed/abandoned turn cannot be resurrected under the SAME turn ID.
NoResurrect == \A a \in A: \A t \in TurnSet:
    (<<a, t>> \in settled /\ turn[a] = t) => state[a] \notin ActiveSet

\* A waiting agent with mail must eventually be Runnable (registry.rs:350-354).
NoLostWakeup == \A a \in A: ~(state[a] = "waitmail" /\ mailbox[a] > 0)

\* Bounded public output within a turn.
BoundedPublish == \A a \in A: published[a] <= 10
====
