//! Host implementations of extension ecosystem sinks (event bus and cache).

#[cfg(feature = "scripting")]
mod bus;
#[cfg(any(feature = "scripting", test))]
mod cache;

#[cfg(feature = "scripting")]
pub(crate) use bus::ExtensionBusSink;
#[cfg(feature = "scripting")]
pub(crate) use cache::ExtensionCacheSink;
