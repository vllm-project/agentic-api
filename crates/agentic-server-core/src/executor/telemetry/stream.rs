//! Stream instrumentation for execution spans and client delivery timing.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use futures::Stream;
use tracing::Span;

use super::metrics::ExecutionClock;

/// A stream polled inside a span, so work done while producing frames —
/// persistence after the last inference round, the outcome guard's `Drop` —
/// is attributed to the request. `tracing`'s `Instrument` covers futures
/// only; this is the stream equivalent.
///
/// Built with [`InstrumentedStream::delivering`] it is also the client-facing
/// relay boundary: it measures how long the transport takes to ask for the
/// next frame after taking one, which is where a slow client's backpressure
/// shows up.
pub struct InstrumentedStream<S> {
    inner: S,
    span: Span,
    delivery: Option<DeliveryTimer>,
}

struct DeliveryTimer {
    clock: ExecutionClock,
    handed_at: Option<Instant>,
}

impl DeliveryTimer {
    /// The transport asked for the next frame: add the wait since it took
    /// the previous one.
    fn resumed(&mut self) {
        if let Some(handed_at) = self.handed_at.take() {
            self.clock.transport_waited(handed_at.elapsed());
        }
    }

    /// The transport took a frame.
    fn handed(&mut self) {
        self.clock.frame_handed();
        self.handed_at = Some(Instant::now());
    }
}

impl<S> InstrumentedStream<S> {
    pub fn new(inner: S, span: Span) -> Self {
        Self {
            inner,
            span,
            delivery: None,
        }
    }

    /// The execution's client-facing frame stream, polled inside the
    /// execution span.
    pub(crate) fn delivering(inner: S, span: Span, clock: ExecutionClock) -> Self {
        Self {
            inner,
            span,
            delivery: Some(DeliveryTimer { clock, handed_at: None }),
        }
    }

    /// A frame stream whose execution runs inside its span on another task.
    /// Delivery is timed without holding the span, which the stream can
    /// outlive: a retained response's events end only when its connection
    /// releases the sink, so holding the span would delay its export until then.
    pub(crate) fn timing_delivery(inner: S, clock: ExecutionClock) -> Self {
        Self::delivering(inner, Span::none(), clock)
    }
}

impl<S: Stream + Unpin> Stream for InstrumentedStream<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        // Before polling: the outcome guard inside `inner` may finalize on
        // this poll and must see the wait that led up to it.
        if let Some(delivery) = &mut this.delivery {
            delivery.resumed();
        }
        let _entered = this.span.enter();
        let polled = Pin::new(&mut this.inner).poll_next(cx);
        if let (Some(delivery), Poll::Ready(Some(_))) = (&mut this.delivery, &polled) {
            delivery.handed();
        }
        polled
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}
