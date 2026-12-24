//! JSON-RPC error code constants. The `-32xxx` range is reserved by JSON-RPC
//! 2.0; domain codes live in the `-32000..=-32099` server-error range.

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

pub const NOT_INITIALIZED: i64 = -32001;
pub const SESSION_NOT_FOUND: i64 = -32002;
pub const INVALID_STATE: i64 = -32003;
pub const CANCELLED: i64 = -32004;
pub const TIMED_OUT: i64 = -32005;
pub const UNSUPPORTED_MEDIA: i64 = -32006;
pub const ATTACHMENT_ERROR: i64 = -32007;
pub const STORAGE_ERROR: i64 = -32008;
pub const CONFLICT: i64 = -32009;
