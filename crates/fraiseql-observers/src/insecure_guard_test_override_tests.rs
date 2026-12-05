use std::sync::{
    Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU8, Ordering},
};

const NONE: u8 = 0;
const FORCE_OFF: u8 = 1;
const FORCE_ON: u8 = 2;

static DECISION: AtomicU8 = AtomicU8::new(NONE);
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Pin the bypass decision for the guard's lifetime; restores the live
/// env-reading path on drop. Serialised against every other pin and
/// against [`env_passthrough_lock`] holders.
pub fn force(allowed: bool) -> BypassGuard {
    let guard = lock();
    DECISION.store(if allowed { FORCE_ON } else { FORCE_OFF }, Ordering::SeqCst);
    BypassGuard { _lock: guard }
}

/// Serialise against pins WITHOUT overriding — for tests whose subject is
/// the real env-parsing/production-marker path.
pub fn env_passthrough_lock() -> MutexGuard<'static, ()> {
    let guard = lock();
    debug_assert_eq!(DECISION.load(Ordering::SeqCst), NONE);
    guard
}

pub(super) fn current() -> Option<bool> {
    match DECISION.load(Ordering::SeqCst) {
        FORCE_OFF => Some(false),
        FORCE_ON => Some(true),
        _ => None,
    }
}

/// RAII pin; dropping restores the env-reading path before the lock frees.
pub struct BypassGuard {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for BypassGuard {
    fn drop(&mut self) {
        DECISION.store(NONE, Ordering::SeqCst);
    }
}
