//! Conversions for `rate_limit_buckets.arrival_at_us`: application wall-clock microseconds since the Unix epoch.

use std::num::TryFromIntError;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{StorageError, StoreResult};

pub(crate) fn micros_since_epoch(time: SystemTime) -> StoreResult<i64> {
    let since_epoch = time.duration_since(UNIX_EPOCH).map_err(|_| time_out_of_range())?;
    i64::try_from(since_epoch.as_micros()).map_err(out_of_range)
}

pub(crate) fn time_from_micros(micros: i64) -> StoreResult<SystemTime> {
    let since_epoch = Duration::from_micros(u64::try_from(micros).map_err(out_of_range)?);
    UNIX_EPOCH.checked_add(since_epoch).ok_or_else(time_out_of_range)
}

pub(crate) fn time_out_of_range() -> StorageError {
    StorageError::Validation("rate-limit time is outside the stored range".to_owned())
}

pub(crate) fn out_of_range(_: TryFromIntError) -> StorageError {
    time_out_of_range()
}
