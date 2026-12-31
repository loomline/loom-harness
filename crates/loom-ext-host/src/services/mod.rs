//! Optional, lazy, zero-OS-thread implementations of the standard host services.

pub mod admission;
pub mod bus;
pub mod cache;
pub mod jobs;
pub mod runtime_types;
pub mod timer;
pub mod ui;
mod ui_handler;

pub use admission::{DefaultInputAdmissionService, InputAdmitter, SessionActivity};
pub use bus::{BusDispatcher, LazyBusService};
pub use cache::{FsCacheService, MemoryCacheService, decode_cache_segment, encode_cache_segment};
pub use jobs::{
    DEFAULT_JOB_LOG_NAMESPACE, JobCompletionSink, JobExecutor, JobRecord, JobStatus,
    ScopedJobService,
};
pub use runtime_types::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings, ExtensionWakeInput, SessionControlRequest,
};
pub use timer::{LazyTimerService, ScheduleTimerRequest, TimerFiredSink, TimerInfo};
pub use ui::{ScopedUiService, UiBrokerBackend};
