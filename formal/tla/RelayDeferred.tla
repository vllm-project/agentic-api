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
\* (index, arrival), so a release pops the queue front: within one release,
\* deferred frames leave in non-decreasing index order and, for one index, in
\* arrival order. A release cannot see frames that have not arrived, so the
\* ordering guarantee is per release window, not across the whole stream: a
\* lower index that arrives after an earlier release is delivered later.
\* A frame is popped only after the sink accepts it, and only one send is in
\* flight at a time because the relay awaits each sink send; a cancelled/failed
\* send keeps the frame and its byte charge. begin_round refuses a new round
\* while frames remain deferred. Terminal frames are withheld from accept and
\* emitted after persistence. deliveredOrder and deliveryRelease record what
\* the sink observed and in which release, so the ordering claims are checked
\* rather than assumed.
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

\* Enough release ids to cover every frame plus rejected/re-popped sends.
MAXR == Cardinality(F) * (MAXB + 1)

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
    deferredOrigin,  \* SUBSET F: frames that were buffered at least once
    inRelease,       \* TRUE while a release call is draining the queue
    release,         \* id of the current release (0 before the first)
    deliveryRelease  \* sequence of release ids parallel to deliveredOrder

vars == <<location, ord, arrival, window, deferred, inFlight, bytes, phase, seq,
          deliveredOrder, deferredOrigin, inRelease, release, deliveryRelease>>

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
    /\ inRelease \in BOOLEAN
    /\ release \in 0..MAXR
    /\ deliveryRelease \in Seq(0..MAXR)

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
    /\ inRelease = FALSE
    /\ release = 0
    /\ deliveryRelease = <<>>

\* Provider frames arrive in `arrival` order; indices may repeat or interleave.
IsNext(f) == \A g \in F: location[g] = "unseen" => arrival[f] <= arrival[g]

\* An open window withholds frames at or after its first hidden call. Frames
\* below the window are delivered directly; frames at or after it are buffered.
\* The window is chosen per execution and does not move: the ordering claims do
\* not depend on when it opens, only that one item does not take both paths.
Withholds(f) == window /= 0 /\ ord[f] >= window

AcceptDirect(f) ==
    /\ phase = "open"
    /\ ~inRelease
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ ~Withholds(f)
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ deliveryRelease' = Append(deliveryRelease, 0)
    /\ UNCHANGED <<ord, arrival, window, deferred, inFlight, bytes, phase, deferredOrigin,
                   inRelease, release>>

AcceptDeferred(f) ==
    /\ phase = "open"
    /\ ~inRelease
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ Withholds(f)
    /\ Cardinality(deferred \cup inFlight) < MAXB
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ deferred' = deferred \cup {f}
    /\ deferredOrigin' = deferredOrigin \cup {f}
    /\ bytes' = bytes + 1
    /\ UNCHANGED <<ord, arrival, window, inFlight, seq, phase, deliveredOrder, inRelease,
                   release, deliveryRelease>>

\* Terminal frames are withheld from accept; the engine emits them later.
WithholdTerminal(f) ==
    /\ phase = "open"
    /\ ~inRelease
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ location' = [location EXCEPT ![f] = "withheld"]
    /\ phase' = "terminal_withheld"
    /\ UNCHANGED <<ord, arrival, window, deferred, inFlight, bytes, seq, deliveredOrder,
                   deferredOrigin, inRelease, release, deliveryRelease>>

\* DeferredFrames keeps the queue sorted by (index, arrival), so its front is
\* the lowest output index and the earliest arrival within that index.
ReleaseBefore(f, g) ==
    \/ ord[f] < ord[g]
    \/ (ord[f] = ord[g] /\ arrival[f] <= arrival[g])

MinRelease(f) == \A g \in deferred: ReleaseBefore(f, g)
MinIndex(f) == \A g \in deferred: ord[f] <= ord[g]

\* A release starts with no send in flight and only sees the frames already
\* buffered. It pops the queue front, so the frames it delivers are in
\* non-decreasing output-index order (and arrival order within one index).
BeginRelease ==
    /\ phase \in {"open", "terminal_withheld"}
    /\ ~inRelease
    /\ inFlight = {}
    /\ deferred /= {}
    /\ release < MAXR
    /\ inRelease' = TRUE
    /\ release' = release + 1
    /\ UNCHANGED <<location, ord, arrival, window, deferred, inFlight, bytes, phase, seq,
                   deliveredOrder, deferredOrigin, deliveryRelease>>

\* Only the current release may pop, and it pops the queue front. The guard
\* looks at `deferred` (frames already buffered) only; it never looks at the
\* location of unseen frames, because the relay cannot see frames that have not
\* arrived. ORDER selects the queue order; STABLE additionally forbids releasing
\* a later arrival within one index.
PopForSend(f) ==
    /\ phase \in {"open", "terminal_withheld"}
    /\ inRelease
    /\ f \in deferred
    /\ inFlight = {}
    /\ (IF ORDER THEN (IF STABLE THEN MinRelease(f) ELSE MinIndex(f)) ELSE TRUE)
    /\ deferred' = deferred \ {f}
    /\ inFlight' = inFlight \cup {f}
    /\ UNCHANGED <<location, ord, arrival, window, bytes, seq, phase, deliveredOrder,
                   deferredOrigin, inRelease, release, deliveryRelease>>

\* Sink accepts the frame: consume sequence, mark delivered, keep byte refund.
SinkAccept(f) ==
    /\ inRelease
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ inFlight' = inFlight \ {f}
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ deliveryRelease' = Append(deliveryRelease, release)
    /\ bytes' = bytes - 1
    /\ UNCHANGED <<ord, arrival, window, deferred, phase, deferredOrigin, inRelease, release>>

\* A cancelled/failed send keeps the frame deferred and refunds nothing.
SinkReject(f) ==
    /\ inRelease
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ inFlight' = inFlight \ {f}
    /\ deferred' = deferred \cup {f}
    /\ UNCHANGED <<ord, arrival, window, bytes, seq, phase, deliveredOrder, deferredOrigin,
                   inRelease, release, deliveryRelease>>

EndRelease ==
    /\ inRelease
    /\ inFlight = {}
    /\ inRelease' = FALSE
    /\ UNCHANGED <<location, ord, arrival, window, deferred, inFlight, bytes, phase, seq,
                   deliveredOrder, deferredOrigin, release, deliveryRelease>>

\* After persistence, withheld terminal frames are emitted and the relay closes
\* only when no deferred/in-flight frames remain.
EmitTerminalAndClose ==
    /\ phase = "terminal_withheld"
    /\ ~inRelease
    /\ deferred = {}
    /\ inFlight = {}
    /\ \A f \in F: location[f] \in {"delivered", "withheld"}
    /\ phase' = "closed"
    /\ seq' = seq + 1
    /\ UNCHANGED <<location, ord, arrival, window, deferred, inFlight, bytes, deliveredOrder,
                   deferredOrigin, inRelease, release, deliveryRelease>>

Next ==
    \/ \E f \in F: AcceptDirect(f)
    \/ \E f \in F: AcceptDeferred(f)
    \/ \E f \in F: WithholdTerminal(f)
    \/ BeginRelease
    \/ \E f \in F: PopForSend(f)
    \/ \E f \in F: SinkAccept(f)
    \/ \E f \in F: SinkReject(f)
    \/ EndRelease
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

\* The delivered sequence records exactly the frames marked delivered, once each,
\* and the parallel release-id sequence has one entry per delivery.
DeliveryRecordConsistent ==
    /\ Len(deliveredOrder) = Cardinality({f \in F: location[f] = "delivered"})
    /\ Len(deliveryRelease) = Len(deliveredOrder)
    /\ \A i, j \in 1..Len(deliveredOrder): i /= j => deliveredOrder[i] /= deliveredOrder[j]

\* The relay can only pop frames it has already buffered, so the ordering
\* guarantee is per release window: within one release, deferred-origin
\* deliveries are in non-decreasing output-index order. Across releases a
\* frame that arrived later may have a lower index; the queue cannot see it.
ReleaseWindowOrdered ==
    \A i, j \in 1..Len(deliveredOrder):
        (i < j
         /\ deliveredOrder[i] \in deferredOrigin
         /\ deliveredOrder[j] \in deferredOrigin
         /\ deliveryRelease[i] = deliveryRelease[j])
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
