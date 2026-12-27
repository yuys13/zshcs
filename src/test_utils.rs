//! Shared test utilities for coordinating environment variable mutations among unit tests.

use std::ffi::{OsStr, OsString};
use std::sync::{Mutex, MutexGuard};

static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// Exclusive lock guard for unit tests that coordinate access to process environment variables.
///
/// Holding an `EnvLock` serializes reads and mutations across unit tests that acquire this
/// lock within the `zshcs` library test binary and restores every modified variable in
/// reverse order when dropped (while `ENV_MUTEX` is still held).
///
/// Note: unrelated threads performing unprotected `std::env::var` / libc `getenv` calls
/// (e.g., spawning subprocesses or creating temp dirs) are outside this lock's guarantee.
/// Prefer passing explicit parameters into functions under test for new code.
pub(crate) struct EnvLock {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvLock {
    /// Acquires the unit-test environment lock.
    pub(crate) fn acquire() -> Self {
        let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    /// Sets `key` to `value` while holding the lock, restoring its previous value on drop.
    pub(crate) fn set<V: AsRef<OsStr>>(&mut self, key: &'static str, value: V) {
        let original = std::env::var_os(key);
        // SAFETY: `self._lock` holds `ENV_MUTEX`, serializing this mutation against other
        // `EnvLock` holders (unprotected reads on unrelated threads remain a separate issue).
        unsafe {
            std::env::set_var(key, value);
        }
        self.saved.push((key, original));
    }

    /// Removes `key` while holding the lock, restoring its previous value on drop.
    pub(crate) fn remove(&mut self, key: &'static str) {
        let original = std::env::var_os(key);
        // SAFETY: `self._lock` holds `ENV_MUTEX`, serializing this mutation against other
        // `EnvLock` holders (unprotected reads on unrelated threads remain a separate issue).
        unsafe {
            std::env::remove_var(key);
        }
        self.saved.push((key, original));
    }
}

impl Drop for EnvLock {
    fn drop(&mut self) {
        // Restore in reverse order while `self._lock` is still held (Rust drops struct
        // fields after `Drop::drop` completes, releasing `ENV_MUTEX` only after restoration).
        while let Some((key, original)) = self.saved.pop() {
            // SAFETY: `self._lock` is still held throughout `Drop::drop`, serializing
            // restoration against other `EnvLock` holders.
            unsafe {
                match original {
                    Some(val) => std::env::set_var(key, val),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_env_lock_restores_set_overwrite_and_remove_in_reverse_order() {
        const KEY: &str = "ZSHCS_TEST_ENV_LOCK_SENTINEL";

        let baseline = {
            let _guard = EnvLock::acquire();
            std::env::var_os(KEY)
        };

        // Leave the variable mutated when dropping so a no-op `Drop::drop` fails.
        {
            let mut env = EnvLock::acquire();
            env.set(KEY, "transient");
            assert_eq!(
                std::env::var_os(KEY).as_deref(),
                Some(OsStr::new("transient"))
            );
        }
        {
            let _guard = EnvLock::acquire();
            assert_eq!(std::env::var_os(KEY), baseline);
        }

        // Verify LIFO restoration across remove, set, overwrite, and remove.
        {
            let mut env = EnvLock::acquire();
            env.remove(KEY);
            assert_eq!(std::env::var_os(KEY), None);

            env.set(KEY, "first");
            assert_eq!(std::env::var_os(KEY).as_deref(), Some(OsStr::new("first")));

            env.set(KEY, "second");
            assert_eq!(std::env::var_os(KEY).as_deref(), Some(OsStr::new("second")));

            env.remove(KEY);
            assert_eq!(std::env::var_os(KEY), None);
        }

        let after = {
            let _guard = EnvLock::acquire();
            std::env::var_os(KEY)
        };
        assert_eq!(after, baseline);
    }

    #[test]
    fn test_env_lock_restores_on_panic_and_recovers_poisoned_mutex() {
        const KEY: &str = "ZSHCS_TEST_ENV_LOCK_PANIC_SENTINEL";

        let baseline = {
            let _guard = EnvLock::acquire();
            std::env::var_os(KEY)
        };

        let result = std::panic::catch_unwind(|| {
            let mut env = EnvLock::acquire();
            env.set(KEY, "panic_val");
            assert_eq!(
                std::env::var_os(KEY).as_deref(),
                Some(OsStr::new("panic_val"))
            );
            panic!("simulated panic while holding EnvLock");
        });
        assert!(result.is_err());

        // Subsequent acquisition must recover from the poisoned mutex and observe restored state.
        let _guard = EnvLock::acquire();
        assert_eq!(std::env::var_os(KEY), baseline);
        ENV_MUTEX.clear_poison();
    }
}
