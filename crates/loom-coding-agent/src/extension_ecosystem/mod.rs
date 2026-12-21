#![allow(unused_imports)]
//! Host implementations of extension ecosystem sinks (event bus and cache).

mod bus;
mod cache;

pub(crate) use bus::ExtensionBusSink;
pub(crate) use cache::ExtensionCacheSink;
