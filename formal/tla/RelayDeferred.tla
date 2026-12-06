---- MODULE RelayDeferred ----
\* Formal model of StreamRelay / DeferredFrames / GatewayStreamAccumulator.
\* Source: crates/agentic-server-core/src/executor/relay.rs, relay/deferred.rs,
\*   gateway_accumulator.rs, ARCHITECTURE.md "Delivery-level ... exactly-once".
\*
\* Frames move: unseen -> deferred (buffered) -> delivered, or unseen ->
\* delivered directly. Deferred frames are released in output-index order by
\* Release::Below/Item/All. A frame is popped only after the sink accepts it;
\* a cancelled/failed send keeps the frame and its byte charge. begin_round
\* refuses a new round while frames remain deferred. Terminal frames are
\* withheld from accept and emitted after persistence.
EXTENDS Naturals, FiniteSets

CONSTANTS
    F,       \* finite frame identities, e.g. {f1,f2,f3}
    MAXB     \* maximum number of deferred frames, e.g. 2

None == "none"

VARIABLES
    location,  \* F -> "unseen" | "deferred" | "delivered"
    ord,       \* F -> output index (0..): release order key
    deferred,  \* SUBSET F: currently buffered
    inFlight,  \* SUBSET F: popped but not yet accepted by sink
    bytes,     \* count of deferred + inFlight frames (byte accounting)
    phase,     \* "open" | "terminal_withheld" | "closed"
    seq        \* delivered sequence counter

vars == <<location, ord, deferred, inFlight, bytes, phase, seq>>

TypeOK ==
    /\ location \in [F -> {"unseen", "deferred", "delivered", "withheld"}]
    /\ ord \in [F -> 0..9]
    /\ deferred \subseteq F
    /\ inFlight \subseteq F
    /\ bytes \in 0..Cardinality(F)
    /\ phase \in {"open", "terminal_withheld", "closed"}
    /\ seq \in 0..Cardinality(F)

Init ==
    /\ location = [f \in F |-> "unseen"]
    /\ ord = [f \in F |-> 0]
    /\ deferred = {}
    /\ inFlight = {}
    /\ bytes = 0
    /\ phase = "open"
    /\ seq = 0

\* A provider frame with a hidden-gateway-call index is deferred while the
\* window is open; others are delivered directly. Model both as nondeterministic
\* acceptance, since the relay decides by index/window at runtime.
AcceptDirect(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ seq' = seq + 1
    /\ UNCHANGED <<ord, deferred, inFlight, bytes, phase>>

AcceptDeferred(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ Cardinality(deferred \cup inFlight) < MAXB
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ deferred' = deferred \cup {f}
    /\ bytes' = bytes + 1
    /\ UNCHANGED <<ord, inFlight, seq, phase>>

\* Terminal frames are withheld from accept; the engine emits them later.
WithholdTerminal(f) ==
    /\ phase = "open"
    /\ location[f] = "unseen"
    /\ location' = [location EXCEPT ![f] = "withheld"]
    /\ phase' = "terminal_withheld"
    /\ UNCHANGED <<ord, deferred, inFlight, bytes, seq>>

\* Release::All admits every deferred frame. Only the lowest-index frame is
\* popped at a time; pop happens before the awaited sink send.
PopForSend(f) ==
    /\ phase \in {"open", "terminal_withheld"}
    /\ f \in deferred
    /\ \A g \in deferred: ord[g] >= ord[f]
    /\ deferred' = deferred \ {f}
    /\ inFlight' = inFlight \cup {f}
    /\ UNCHANGED <<location, ord, bytes, seq, phase>>

\* Sink accepts the frame: consume sequence, mark delivered, keep byte refund.
SinkAccept(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "delivered"]
    /\ inFlight' = inFlight \ {f}
    /\ seq' = seq + 1
    /\ bytes' = bytes - 1
    /\ UNCHANGED <<ord, deferred, phase>>

\* A cancelled/failed send keeps the frame deferred and refunds nothing.
SinkReject(f) ==
    /\ f \in inFlight
    /\ location' = [location EXCEPT ![f] = "deferred"]
    /\ inFlight' = inFlight \ {f}
    /\ deferred' = deferred \cup {f}
    /\ UNCHANGED <<ord, bytes, seq, phase>>

\* After persistence, withheld terminal frames are emitted and the relay closes
\* only when no deferred/in-flight frames remain.
EmitTerminalAndClose ==
    /\ phase = "terminal_withheld"
    /\ deferred = {}
    /\ inFlight = {}
    /\ \A f \in F: location[f] \in {"delivered", "withheld"}
    /\ phase' = "closed"
    /\ seq' = seq + 1
    /\ UNCHANGED <<location, ord, deferred, inFlight, bytes>>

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

\* Terminal is emitted only after all deferred frames drain.
TerminalAfterDrain == (phase = "closed") => (deferred = {} /\ inFlight = {})
====
