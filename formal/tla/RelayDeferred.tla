---- MODULE RelayDeferred ----
\* Formal model of StreamRelay / DeferredFrames / GatewayStreamAccumulator.
\* Source: crates/agentic-server-core/src/executor/relay.rs, relay/deferred.rs,
\*   gateway_accumulator.rs, ARCHITECTURE.md "Delivery-level ... exactly-once".
\*
\* Frames move: unseen -> deferred (buffered) -> delivered, or unseen ->
\* delivered directly. A frame's output index (ord) may repeat: one output item
\* emits several frames (added, delta, done). Arrival rank (arrival) is a
\* separate total order, and provider frames are accepted in that order, so
\* indices may interleave. DeferredFrames keeps its queue sorted by
\* (index, arrival), so release preserves the arrival order of frames that
\* share one output index. A frame is popped only after the sink accepts it,
\* and only one send is in flight at a time because the relay awaits each sink
\* send; a cancelled/failed send keeps the frame and its byte charge.
\* begin_round refuses a new round while frames remain deferred. Terminal
\* frames are withheld from accept and emitted after persistence.
\* deliveredOrder records what the sink observed, so the ordering claims are
\* checked rather than assumed.
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    F,       \* finite frame identities, e.g. {f1,f2,f3}
    MAXB,    \* maximum number of deferred frames, e.g. 2
    MAXI,    \* number of distinct output indices, e.g. 2. Repeats are explored
             \* whenever |F| > MAXI, so one item's frames share an index.
    ORDER,   \* TRUE: release deferred frames by output index. FALSE: pop an
             \* arbitrary deferred frame, reproducing the cross-index reorder.
    STABLE   \* TRUE: within one index, release in arrival order. FALSE: allow
             \* a same-index swap, reproducing the within-item reorder.

None == "none"

VARIABLES
    location,        \* F -> "unseen" | "deferred" | "delivered" | "withheld"
    ord,             \* F -> 1..MAXI: output index (may repeat)
    arrival,         \* F -> 1..Cardinality(F): provider arrival rank (a permutation)
    window,          \* 0 = no hidden window; else the first withheld index
    deferred,        \* SUBSET F: currently buffered
    inFlight,        \* SUBSET F: popped but not yet accepted by sink
    bytes,           \* count of deferred + inFlight frames (byte accounting)
    phase,           \* "open" | "terminal_withheld" | "closed"
    seq,             \* delivered sequence counter
    deliveredOrder,  \* sequence of frames in the order the sink accepted them
    deferredOrigin   \* SUBSET F: frames that were buffered at least once

vars == <<location, ord, arrival, window, deferred, inFlight, bytes, phase, seq,
          deliveredOrder, deferredOrigin>>

TypeOK ==
    /\ location \in [F -> {"unseen", "deferred", "delivered", "withheld"}]
    /\ ord \in [F -> 1..MAXI]
    /\ arrival \in [F -> 1..Cardinality(F)]
    /\ \A f, g \in F: f /= g => arrival[f] /= arrival[g]
    /\ window \in 0..MAXI
    /\ deferred \subseteq F
    /\ inFlight \subseteq F
    /\ bytes \in 0..Cardinality(F)
    /\ phase \in {"open", "terminal_withheld", "closed"}
    /\ seq \in 0..Cardinality(F)
    /\ deliveredOrder \in Seq(F)
    /\ deferredOrigin \subseteq F

\* Explore every output-index assignment (repeats allowed) and every provider
\* arrival permutation, so ordering cannot be established by one degenerate map.
Init ==
    /\ location = [f \in F |-> "unseen"]
    /\ ord \in [F -> 1..MAXI]
    /\ arrival \in [F -> 1..Cardinality(F)]
    /\ \A f, g \in F: f /= g => arrival[f] /= arrival[g]
    /\ window \in 0..MAXI
    /\ deferred = {}
    /\ inFlight = {}
    /\ bytes = 0
    /\ phase = "open"
    /\ seq = 0
    /\ deliveredOrder = <<>>
    /\ deferredOrigin = {}

\* Provider frames arrive in `arrival` order; indices may repeat or interleave.
IsNext(f) == \A g \in F: location[g] = "unseen" => arrival[f] <= arrival[g]

\* An open window withholds frames at or after its first hidden call. Frames
\* below the window are delivered directly; frames at or after it are buffered.
\* The window is chosen per execution and does not move: the ordering claims do
\* not depend on when it opens, only that one item does not take both paths.
Withholds(f) == window /= 0 /\ ord[f] >= window

AcceptDirect(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ ~Withholds(f)
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ UNCHANGED <<ord, arrival, window, deferred, inFlight, bytes, phase, deferredOrigin>>

AcceptDeferred(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ Withholds(f)
    /\ Cardinality(deferred \cup inFlight) < MAXB
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ deferred' = deferred \cup {f}
    /\ deferredOrigin' = deferredOrigin \cup {f}
    /\ bytes' = bytes + 1
    /\ UNCHANGED <<ord, arrival, window, inFlight, seq, phase, deliveredOrder>>

\* Terminal frames are withheld from accept; the engine emits them later.
WithholdTerminal(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ location' = [location EXCEPT ![f] = "withheld"]
    /\ phase' = "terminal_withheld"
    /\ UNCHANGED <<ord, arrival, window, deferred, inFlight, bytes, seq, deliveredOrder,
                   deferredOrigin>>

\* DeferredFrames keeps the queue sorted by (index, arrival), so its front is
\* the lowest output index and the earliest arrival within that index.
ReleaseBefore(f, g) ==
    \/ ord[f] < ord[g]
    \/ (ord[f] = ord[g] /\ arrival[f] <= arrival[g])

MinRelease(f) == \A g \in deferred: ReleaseBefore(f, g)
MinIndex(f) == \A g \in deferred: ord[f] <= ord[g]

\* Do not release a frame before every earlier release-key frame has arrived.
\* The relay only pops frames the current release admits; a frame whose
\* predecessor has not been ingested yet stays queued behind it.
NoEarlierUnseen(f) == \A g \in F: location[g] = "unseen" => ~ReleaseBefore(g, f)

\* A release admits the queue front, so a frame stays queued until every
\* earlier release-key frame has arrived. Only one send is in flight at a time
\* (the relay awaits each sink send). ORDER selects the queue order; STABLE
\* additionally forbids releasing a later arrival within one index.
PopForSend(f) ==
    /\ phase \in {"open", "terminal_withheld"}
    /\ f \in deferred
    /\ inFlight = {}
    /\ NoEarlierUnseen(f)
    /\ (IF ORDER THEN (IF STABLE THEN MinRelease(f) ELSE MinIndex(f)) ELSE TRUE)
    /\ deferred' = deferred \ {f}
    /\ inFlight' = inFlight \cup {f}
    /\ UNCHANGED <<location, ord, arrival, window, bytes, seq, phase, deliveredOrder,
                   deferredOrigin>>

\* Sink accepts the frame: consume sequence, mark delivered, keep byte refund.
SinkAccept(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ inFlight' = inFlight \ {f}
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ bytes' = bytes - 1
    /\ UNCHANGED <<ord, arrival, window, deferred, phase, deferredOrigin>>

\* A cancelled/failed send keeps the frame deferred and refunds nothing.
SinkReject(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ inFlight' = inFlight \ {f}
    /\ deferred' = deferred \cup {f}
    /\ UNCHANGED <<ord, arrival, window, bytes, seq, phase, deliveredOrder, deferredOrigin>>

\* After persistence, withheld terminal frames are emitted and the relay closes
\* only when no deferred/in-flight frames remain.
EmitTerminalAndClose ==
    /\ phase = "terminal_withheld"
    /\ deferred = {}
    /\ inFlight = {}
    /\ \A f \in F: location[f] \in {"delivered", "withheld"}
    /\ phase' = "closed"
    /\ seq' = seq + 1
    /\ UNCHANGED <<location, ord, arrival, window, deferred, inFlight, bytes, deliveredOrder,
                   deferredOrigin>>

Next ==
    \/ \E f \in F: AcceptDirect(f)
    \/ \E f \in F: AcceptDeferred(f)
    \/ \E f \in F: WithholdTerminal(f)
    \/ \E f \in F: PopForSend(f)
    \/ \E f \in F: SinkAccept(f)
    \/ \E f \in F: SinkReject(f)
    \/ EmitTerminalAndClose

Spec == Init /\ [][Next]_vars

\* ---- Contract invariants ----

\* byte account equals the number of buffered/in-flight frames.
ByteConsistent == bytes = Cardinality(deferred \cup inFlight)

\* A frame is delivered at most once (location is monotone to delivered).
NoDoubleDelivery == \A f \in F: ~(location[f] = "delivered" /\ f \in (deferred \cup inFlight))

\* Deferred buffer is bounded.
BoundedDeferred == Cardinality(deferred) <= MAXB

\* Sequence advances once per delivered frame (direct + sink-accepted + terminal).
\* We only assert it never exceeds the frame count.
SeqBounded == seq <= Cardinality(F) + 1

\* The delivered sequence records exactly the frames marked delivered, once each.
DeliveryRecordConsistent ==
    /\ Len(deliveredOrder) = Cardinality({f \in F: location[f] = "delivered"})
    /\ \A i, j \in 1..Len(deliveredOrder): i /= j => deliveredOrder[i] /= deliveredOrder[j]

\* Deferred-origin frames are delivered in non-decreasing output-index order.
\* Repeated indices are allowed; direct deliveries may interleave.
ReleaseOrdered ==
    \A i, j \in 1..Len(deliveredOrder):
        (i < j
         /\ deliveredOrder[i] \in deferredOrigin
         /\ deliveredOrder[j] \in deferredOrigin)
        => ord[deliveredOrder[i]] <= ord[deliveredOrder[j]]

\* Frames of one output item keep their provider arrival order: added, delta,
\* and done for the same index cannot be reordered.
StableWithinIndex ==
    \A i, j \in 1..Len(deliveredOrder):
        (i < j /\ ord[deliveredOrder[i]] = ord[deliveredOrder[j]])
        => arrival[deliveredOrder[i]] < arrival[deliveredOrder[j]]

\* Terminal is emitted only after all deferred frames drain.
TerminalAfterDrain == (phase = "closed") => (deferred = {} /\ inFlight = {})
====
