//! HTTP head parsing: request side (with proxy routing semantics) and
//! response side (body-length classification). These modules are pure
//! parsing layers — no pool, no relay, no policy.

pub mod request;
pub mod response;

pub(crate) use request::is_100_continue;
pub use request::{HeadError, RequestHead, Span, Target, classify, read_head, rewrite_head_into};
pub use response::{RespError, ResponseHead, read_response_head};
pub(crate) use response::{force_close, is_informational, read_response_head_timed};

/// Parser header-array capacity (proxy clients are small; 64 is generous).
pub(crate) const MAX_HEADERS: usize = 64;

/// Maximum informational responses accepted before a final response.
pub(crate) const MAX_INFORMATIONAL_RESPONSES: usize = 16;
