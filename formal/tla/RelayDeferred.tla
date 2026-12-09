---- MODULE RelayDeferred ----
\* Formal model of StreamRelay / DeferredFrames / GatewayStreamAccumulator.
\* Source: crates/agentic-server-core/src/executor/relay.rs, relay/deferred.rs,
\*   gateway_accumulator.rs, ARCHITECTURE.md "Delivery-level ... exactly-once".
\*
\* Frames move: unseen -> deferred (buffered) -> delivered, or unseen ->
\* delivered directly. Every frame carries a distinct output index (ord), and
\* deferred frames are released in index order by Release::Below/Item/All. A
\* frame is popped only after the sink accepts it, and only one send is in
\* flight at a time because the relay awaits each sink send; a cancelled/failed
\* send keeps the frame and its byte charge. begin_round refuses a new round
\* while frames remain deferred. Terminal frames are withheld from accept and
\* emitted after persistence. deliveredOrder records what the sink observed, so
\* the ordering claim is checked rather than assumed.
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    F,       \* finite frame identities, e.g. {f1,f2,f3}
    MAXB,    \* maximum number of deferred frames, e.g. 2
    ORDER    \* TRUE: release deferred frames in index order. FALSE: pop an
             \* arbitrary deferred frame, reproducing the reordering regression.

None == "none"

VARIABLES
    location,        \* F -> "unseen" | "deferred" | "delivered" | "withheld"
    ord,             \* F -> distinct output index (release order key)
    deferred,        \* SUBSET F: currently buffered
    inFlight,        \* SUBSET F: popped but not yet accepted by sink
    bytes,           \* count of deferred + inFlight frames (byte accounting)
    phase,           \* "open" | "terminal_withheld" | "closed"
    seq,             \* delivered sequence counter
    deliveredOrder,  \* sequence of frames in the order the sink accepted them
    deferredOrigin   \* SUBSET F: frames that were buffered at least once

vars == <<location, ord, deferred, inFlight, bytes, phase, seq, deliveredOrder, deferredOrigin>>

TypeOK ==
    /\ location \in [F -> {"unseen", "deferred", "delivered", "withheld"}]
    /\ ord \in [F -> 1..Cardinality(F)]
    /\ \A f, g \in F: f /= g => ord[f] /= ord[g]
    /\ deferred \subseteq F
    /\ inFlight \subseteq F
    /\ bytes \in 0..Cardinality(F)
    /\ phase \in {"open", "terminal_withheld", "closed"}
    /\ seq \in 0..Cardinality(F)
    /\ deliveredOrder \in Seq(F)
    /\ deferredOrigin \subseteq F

\* Frames start with distinct output indices: every permutation of 1..|F| is
\* explored, so ordering cannot be established by a single degenerate mapping.
Init ==
    /\ location = [f \in F |-> "unseen"]
    /\ ord \in [F -> 1..Cardinality(F)]
    /\ \A f, g \in F: f /= g => ord[f] /= ord[g]
    /\ deferred = {}
    /\ inFlight = {}
    /\ bytes = 0
    /\ phase = "open"
    /\ seq = 0
    /\ deliveredOrder = <<>>
    /\ deferredOrigin = {}

\* Provider frames arrive in output-index order, so only the lowest-index
\* unseen frame may be accepted next. Without this, a lower-index frame that
\* arrives after a higher one was already released would look like a reorder
\* even though the relay never buffered it.
IsNext(f) == \A g \in F: location[g] = "unseen" => ord[f] <= ord[g]

\* A provider frame with a hidden-gateway-call index is deferred while the
\* window is open; others are delivered directly. Model both as nondeterministic
\* acceptance, since the relay decides by index/window at runtime.
AcceptDirect(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ UNCHANGED <<ord, deferred, inFlight, bytes, phase, deferredOrigin>>

AcceptDeferred(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ IsNext(f)
    /\ Cardinality(deferred \cup inFlight) < MAXB
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ deferred' = deferred \cup {f}
    /\ deferredOrigin' = deferredOrigin \cup {f}
    /\ bytes' = bytes + 1
    /\ UNCHANGED <<ord, inFlight, seq, phase, deliveredOrder>>

\* Terminal frames are withheld from accept; the engine emits them later.
WithholdTerminal(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ location' = [location EXCEPT ![f] = "withheld"]
    /\ phase' = "terminal_withheld"
    /\ UNCHANGED <<ord, deferred, inFlight, bytes, seq, deliveredOrder, deferredOrigin>>

\* Release::All admits every deferred frame. Only one send is in flight at a
\* time (the relay awaits each sink send), and with ORDER the next frame must
\* have the lowest output index still buffered.
PopForSend(f) ==
    /\ phase \in {"open", "terminal_withheld"}
    /\ f \in deferred
    /\ inFlight = {}
    /\ (IF ORDER THEN \A g \in deferred: ord[g] >= ord[f] ELSE TRUE)
    /\ deferred' = deferred \ {f}
    /\ inFlight' = inFlight \cup {f}
    /\ UNCHANGED <<location, ord, bytes, seq, phase, deliveredOrder, deferredOrigin>>

\* Sink accepts the frame: consume sequence, mark delivered, keep byte refund.
SinkAccept(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ inFlight' = inFlight \ {f}
    /\ seq' = seq + 1
    /\ deliveredOrder' = Append(deliveredOrder, f)
    /\ bytes' = bytes - 1
    /\ UNCHANGED <<ord, deferred, phase, deferredOrigin>>

\* A cancelled/failed send keeps the frame deferred and refunds nothing.
SinkReject(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ inFlight' = inFlight \ {f}
    /\ deferred' = deferred \cup {f}
    /\ UNCHANGED <<ord, bytes, seq, phase, deliveredOrder, deferredOrigin>>

\* After persistence, withheld terminal frames are emitted and the relay closes
\* only when no deferred/in-flight frames remain.
EmitTerminalAndClose ==
    /\ phase = "terminal_withheld"
    /\ deferred = {}
    /\ inFlight = {}
    /\ \A f \in F: location[f] \in {"delivered", "withheld"}
    /\ phase' = "closed"
    /\ seq' = seq + 1
    /\ UNCHANGED <<location, ord, deferred, inFlight, bytes, deliveredOrder, deferredOrigin>>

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

\* Frames that were buffered reach the sink in ascending output-index order.
\* Direct deliveries may interleave; only deferred-origin deliveries are ordered.
ReleaseOrdered ==
    \A i, j \in 1..Len(deliveredOrder):
        (i < j
         /\ deliveredOrder[i] \in deferredOrigin
         /\ deliveredOrder[j] \in deferredOrigin)
        => ord[deliveredOrder[i]] < ord[deliveredOrder[j]]

\* Terminal is emitted only after all deferred frames drain.
TerminalAfterDrain == (phase = "closed") => (deferred = {} /\ inFlight = {})
====
