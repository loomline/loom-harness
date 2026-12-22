//! Host-owned runtime control, wake, and settings types re-exported from [`loom_ext::abi`].

pub use loom_ext::abi::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings, ExtensionWakeInput, SessionControlRequest,
};
