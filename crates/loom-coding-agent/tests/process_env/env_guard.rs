#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock() -> EnvGuard {
    EnvGuard::new()
}

pub(crate) struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    pub(crate) fn new() -> Self {
        Self {
            _lock: ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner()),
            saved: Vec::new(),
        }
    }

    pub(crate) fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in the `process_env` binary serializes
        // process-environment access through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }

    pub(crate) fn remove(&mut self, key: &'static str) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in the `process_env` binary serializes
        // process-environment access through `ENV_LOCK`.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in the `process_env` binary serializes
            // process-environment access through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}
