//! Helper bridge for synchronous Lua calls into async `HostServiceRouter`
//! methods, plus the hardened Lua standard-library constructor.
//!
//! Lua callbacks run on each extension's dedicated OS thread. Calling async
//! router futures runs on the host's Tokio runtime handle (or a single shared
//! fallback runtime when spawned outside Tokio) instead of spawning a new OS
//! thread and current-thread runtime per call.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use loom_core::{CancellationToken, LoomError};
use mlua::{Function, Lua, LuaOptions, MultiValue, Result as LuaResult, StdLib, Table, Value};

/// Default per-VM memory cap for isolated Lua extensions (64 MiB).
pub(crate) const DEFAULT_LUA_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

static FALLBACK_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Returns a persistent fallback Tokio runtime handle for callers that do not
/// supply an explicit long-lived runtime handle.
pub(crate) fn shared_bridge_handle() -> tokio::runtime::Handle {
    FALLBACK_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("loom-lua-bridge")
                .enable_all()
                .build()
                .expect("failed to build shared Lua bridge runtime")
        })
        .handle()
        .clone()
}

/// Resolves the Tokio runtime handle used for bridge calls.
///
/// Deliberately does NOT capture `Handle::try_current()` implicitly because
/// hosts may invoke `load_generation` inside a short-lived `block_on` runtime
/// that drops before later VM callbacks execute.
pub(crate) fn resolve_bridge_handle(
    explicit: Option<&tokio::runtime::Handle>,
) -> tokio::runtime::Handle {
    explicit.cloned().unwrap_or_else(shared_bridge_handle)
}

/// Creates a hardened Lua state for isolated extensions:
/// - omits `io`, `debug`, `loadfile`, and `dofile`,
/// - strips `string.dump`, `package.loadlib`, `package.searchpath`,
///   `package.path`, `package.cpath`, and all `package.searchers` except
///   `package.preload` (index 1),
/// - wraps `load` to allow only text-mode (`"t"`) chunks (rejecting bytecode),
/// - restricts `os` (and `package.loaded.os`) to pure time helpers
///   (`time`, `date`, `clock`, `difftime`),
/// - caps VM memory at [`DEFAULT_LUA_MEMORY_LIMIT_BYTES`].
pub(crate) fn create_sandboxed_lua() -> LuaResult<Lua> {
    let stdlib = StdLib::COROUTINE
        | StdLib::TABLE
        | StdLib::STRING
        | StdLib::UTF8
        | StdLib::MATH
        | StdLib::OS
        | StdLib::PACKAGE;
    let lua = Lua::new_with(stdlib, LuaOptions::default())?;
    lua.set_memory_limit(DEFAULT_LUA_MEMORY_LIMIT_BYTES)?;
    let globals = lua.globals();
    for forbidden in ["io", "debug", "loadfile", "dofile"] {
        globals.set(forbidden, Value::Nil)?;
    }
    if let Ok(string_tbl) = globals.get::<Table>("string") {
        string_tbl.set("dump", Value::Nil)?;
    }
    if let Ok(raw_load) = globals.get::<Function>("load") {
        let safe_load = lua.create_function(
            move |lua,
                  (chunk, chunkname, mode, env): (
                Value,
                Option<Value>,
                Option<Value>,
                Option<Value>,
            )|
                  -> LuaResult<MultiValue> {
                match mode {
                    None | Some(Value::Nil) => {}
                    Some(Value::String(ref s)) if s.to_str().ok().as_deref() == Some("t") => {}
                    Some(_) => {
                        let msg = lua.create_string(
                            "binary bytecode loading is disabled; only text mode \"t\" is permitted",
                        )?;
                        return Ok(MultiValue::from_vec(vec![Value::Nil, Value::String(msg)]));
                    }
                }
                let text_mode = Value::String(lua.create_string("t")?);
                let mut args = vec![chunk, chunkname.unwrap_or(Value::Nil), text_mode];
                if let Some(env) = env {
                    args.push(env);
                }
                raw_load.call(MultiValue::from_vec(args))
            },
        )?;
        globals.set("load", safe_load)?;
    }
    let safe_os = lua.create_table()?;
    if let Ok(os) = globals.get::<Table>("os") {
        for key in ["time", "date", "clock", "difftime"] {
            if let Ok(val) = os.get::<Value>(key) {
                safe_os.set(key, val)?;
            }
        }
    }
    globals.set("os", safe_os.clone())?;
    if let Ok(package) = globals.get::<Table>("package") {
        package.set("loadlib", Value::Nil)?;
        package.set("searchpath", Value::Nil)?;
        package.set("path", "")?;
        package.set("cpath", "")?;
        if let Ok(loaded) = package.get::<Table>("loaded") {
            loaded.set("os", safe_os)?;
            loaded.set("io", Value::Nil)?;
            loaded.set("debug", Value::Nil)?;
        }
        if let Ok(preload) = package.get::<Table>("preload") {
            preload.set("os", Value::Nil)?;
            preload.set("io", Value::Nil)?;
            preload.set("debug", Value::Nil)?;
        }
        if let Ok(searchers) = package.get::<Table>("searchers") {
            // Keep only the in-memory `package.preload` searcher (index 1);
            // drop Lua host-file path searcher (2) and native C loaders (3+).
            let len = searchers.raw_len();
            for idx in 2..=len {
                searchers.raw_set(idx, Value::Nil)?;
            }
        }
    }
    Ok(lua)
}

/// RAII guard mirroring the active call's `CancellationToken` onto the VM's
/// shared slot so `IsolatedVm::shutdown` can proactively cancel blocked calls.
pub(crate) struct ActiveCancelSlotGuard {
    slot: Arc<Mutex<Option<CancellationToken>>>,
    previous: Option<CancellationToken>,
}

impl ActiveCancelSlotGuard {
    pub(crate) fn enter(
        slot: &Arc<Mutex<Option<CancellationToken>>>,
        shutdown: &AtomicBool,
        token: CancellationToken,
    ) -> Self {
        let previous = slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(token.clone());
        // Re-check shutdown after publishing the token so a concurrent
        // `shutdown()` that set the flag before locking `slot` cannot miss it.
        if shutdown.load(Ordering::Acquire) {
            token.cancel();
        }
        Self {
            slot: Arc::clone(slot),
            previous,
        }
    }
}

impl Drop for ActiveCancelSlotGuard {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = self.previous.take();
    }
}

/// Runs one async host-service future on `handle` (or the shared fallback
/// runtime) and waits for completion, aborting the wait promptly if
/// `shutdown_cancel` fires.
pub(crate) fn block_on_handle<T, F>(
    what: &str,
    handle: Option<&tokio::runtime::Handle>,
    shutdown_cancel: Option<&CancellationToken>,
    future: F,
) -> LuaResult<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T, LoomError>> + Send + 'static,
{
    let handle = resolve_bridge_handle(handle);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<T, LoomError>>(1);
    let shutdown_cancel = shutdown_cancel.cloned();
    handle.spawn(async move {
        let outcome = match shutdown_cancel {
            Some(token) => tokio::select! {
                biased;
                result = future => result,
                () = token.cancelled() => Err(LoomError::cancel()),
            },
            None => future.await,
        };
        let _ = tx.send(outcome);
    });
    match rx.recv() {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(mlua::Error::RuntimeError(format!(
            "{what}: {}",
            error.message
        ))),
        Err(_) => Err(mlua::Error::RuntimeError(format!(
            "{what}: extension bridge task cancelled"
        ))),
    }
}
