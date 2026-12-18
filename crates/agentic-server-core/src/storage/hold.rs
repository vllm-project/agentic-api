//! Keeps a `store: false` background response stored while turns that continue it run.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

use super::models::response;
use super::pool::{DbPool, DbResult};
use super::types::LeaseTiming;

/// A turn's hold on the `store: false` background response it continues. The response's retention still ends on
/// time for every read, but maintenance on any instance keeps its row, which storing the turn needs, until the hold
/// lapses. Dropping the hold stops its renewal, so it lapses within one lease, as it does if the instance stops.
#[derive(Debug)]
pub struct ResponseHold {
    _renewal: AbortOnDropHandle<()>,
}

impl ResponseHold {
    /// Hold `response_id` until the hold is dropped, or return `None` when the response is gone.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub(super) async fn acquire(pool: &Arc<DbPool>, response_id: &str, timing: LeaseTiming) -> DbResult<Option<Self>> {
        if !hold_for(pool, response_id, timing.lease).await? {
            return Ok(None);
        }
        let (pool, id) = (Arc::clone(pool), response_id.to_owned());
        let renewal = tokio::spawn(async move {
            let mut renewals = interval_at(Instant::now() + timing.renew_every, timing.renew_every);
            renewals.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                renewals.tick().await;
                match hold_for(&pool, &id, timing.lease).await {
                    Ok(true) => {}
                    // A client deleted the response; storing the turn reports it.
                    Ok(false) => return,
                    Err(error) => warn!(response_id = %id, %error, "cannot renew the hold on a continued response"),
                }
            }
        });
        Ok(Some(Self {
            _renewal: AbortOnDropHandle::new(renewal),
        }))
    }
}

/// Hold `response_id` for `period` from now, without renewal; a hold that lasts longer is kept. Returns whether the
/// response was still there.
///
/// # Errors
/// Returns an error if the update fails.
pub(super) async fn hold_for(pool: &DbPool, response_id: &str, period: Duration) -> DbResult<bool> {
    response::hold(pool, response_id, LeaseTiming::deadline(period)).await
}
