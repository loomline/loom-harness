//! Helper thread bridge for synchronous Lua calls into async
//! `ExtensionContext` methods.
//!
//! Lua callbacks run on the actor's current-thread Tokio runtime. Blocking on
//! that runtime from inside a callback would deadlock, so each async context
//! call is driven to completion on a scoped helper OS thread with its own
//! current-thread runtime.

use std::future::Future;

use loom_core::{ErrorKind, LoomError};
use mlua::Result as LuaResult;

/// Runs one async context future on a scoped helper thread and joins it.
/// Callers must ensure the future does not await work that needs the calling
/// actor thread; in particular a `BusSink::publish` implementation whose
/// subscriber dispatch goes through the publishing actor must queue
/// asynchronously instead of awaiting actor replies.
pub(crate) fn block_on_context<T, F>(what: &str, future: F) -> LuaResult<T>
where
    T: Send,
    F: Future<Output = Result<T, LoomError>> + Send,
{
    let joined = std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<T, LoomError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        LoomError::new(
                            ErrorKind::Internal,
                            format!("failed to start extension bridge runtime: {error}"),
                        )
                    })?;
                runtime.block_on(future)
            })
            .join()
    });
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(mlua::Error::RuntimeError(format!(
            "{what}: {}",
            error.message
        ))),
        Err(_) => Err(mlua::Error::RuntimeError(format!(
            "{what}: extension bridge thread panicked"
        ))),
    }
}
