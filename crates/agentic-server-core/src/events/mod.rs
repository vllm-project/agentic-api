pub(crate) mod messages;
pub mod normalize;
mod sse;
pub mod types;
mod validate;

pub use normalize::normalize_sse_line;
pub(crate) use normalize::{normalize_sse_data_checked, response_sampling};
pub use sse::{ClassifiedSseLine, SseLine};
pub use types::{EventFrame, EventPayload, SSEEventType, SSEItemType, WireEvent};
pub(crate) use validate::{
    UpstreamResponse, UpstreamStatus, ValidatedFrame, expected_item_type, output_item_identity, validate_frame,
};
