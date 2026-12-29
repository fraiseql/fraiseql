//! How many records of refused requests one client writes: the first
//! `audit_refusals_per_window` in each window, then one summary of the rest.
//!
//! A request refused for its credential or its tenant costs its sender one request, and
//! its record costs the server a log line, so records are counted per client and the
//! surplus is summarised. A denial of what a principal selected is always recorded: it
//! follows authentication, so its sender is known.
//!
//! **What is counted together.** A key is the kind of refusal, the client address and, for
//! a tenant refusal, the tenant of the authenticated principal: never the tenant a request
//! names, so naming a new tenant does not earn a new count. The address is the one the
//! record names ([`Origin::address`]): every transport reads it by the rate limiter's rule,
//! `X-Forwarded-For` from a trusted proxy included, and an `IPv6` address counts by its /64.
//! A request with no address counts under one shared key. Work the server runs later for a
//! stored caller (an async operation, a function) has no client: it counts per kind of work
//! and per tenant the work runs as, which the server stored.
//!
//! **What is bounded.** Each key writes at most `audit_refusals_per_window` records and one
//! summary per window, so a client writes up to twice that, one count per kind; and at most 10 000
//! keys are kept: past that, the key refused least recently is summarised and dropped. A sender
//! with many addresses still writes that many records per address, and the count is per process:
//! `R` replicas write up to `R` times as many.
//!
//! **When a summary is written.** When the key's next refusal opens a new window, when the
//! key is dropped for room, at the next sweep after its window closes (the server sweeps
//! once a window), and on a graceful shutdown. A process that is killed loses the summaries
//! it had not written.

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime},
};

use fraiseql_auth::audit::logger::{AuditEntry, AuditEventType, SecretType};
use fraiseql_core::schema::{CompiledSchema, EnterpriseSecurityConfig};

use super::{Kind, Origin};

/// The keys kept at once.
pub(super) const KEY_CAP: usize = 10_000;

/// The key of a request that names no address.
const UNKNOWN: &str = "unknown";

/// The step a summary record is written at.
pub const SUMMARY: &str = "summary";

/// How refused requests are recorded, as the server's schema says: `[security.enterprise]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefusalRecords {
    /// Whether a refused request is recorded at all: `audit_logging_enabled`.
    pub enabled:    bool,
    /// The records one key writes in a window: `audit_refusals_per_window`.
    pub per_window: NonZeroU32,
    /// The window: `audit_refusal_window_seconds`.
    pub window:     Duration,
}

impl RefusalRecords {
    /// What `schema` says. A schema without `[security.enterprise]` (one built in code; the
    /// compiler always writes the section) records refused requests, as the section's
    /// defaults do.
    #[must_use]
    pub fn from_schema(schema: &CompiledSchema) -> Self {
        schema
            .security
            .as_ref()
            .and_then(|security| security.enterprise.as_ref())
            .map_or_else(Self::default, Self::from_section)
    }

    fn from_section(section: &EnterpriseSecurityConfig) -> Self {
        Self {
            enabled:    section.audit_logging_enabled,
            per_window: section.audit_refusals_per_window,
            window:     Duration::from_secs(section.audit_refusal_window_seconds.get().into()),
        }
    }
}

impl Default for RefusalRecords {
    fn default() -> Self {
        Self::from_section(&EnterpriseSecurityConfig::default())
    }
}

/// What a refused request's records are counted under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    kind:    Kind,
    address: String,
    tenant:  Option<String>,
}

impl Key {
    /// The key a refusal of `kind` of a request from `origin`, which named `requested` as
    /// its tenant, counts under: `None` for a denial, which is not counted.
    pub(super) fn of(kind: Kind, origin: &Origin, requested: Option<&str>) -> Option<Self> {
        if kind == Kind::AuthorizationDenied {
            return None;
        }
        let tenant = if origin.work().is_some() {
            // Stored work: `requested` is the tenant the server stored it for.
            origin.tenant().or(requested)
        } else if kind == Kind::AdmissionRefused {
            // The principal's tenant, never the one the request names.
            origin.tenant()
        } else {
            None
        };
        let address = origin.address();
        Some(Self {
            kind,
            address: if address.is_empty() {
                UNKNOWN.to_owned()
            } else {
                // Already grouped when read by the rate limiter's rule; a bare address
                // (the admin plane's peer) is grouped here.
                crate::middleware::rate_limit::normalise_ip_key(address)
                    .unwrap_or_else(|| address.to_owned())
            },
            tenant: tenant.map(str::to_owned),
        })
    }
}

/// One key's current window.
#[derive(Debug)]
struct Window {
    /// When it opened.
    opened:     Instant,
    /// When it opened, as the summary names it.
    opened_at:  SystemTime,
    /// The records it wrote.
    written:    u32,
    /// The records it did not write.
    suppressed: u64,
    /// When the key was last refused, in [`Limiter::clock`] ticks.
    used:       u64,
}

/// The record that `suppressed` refusals of a key were not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Summary {
    key:        Key,
    suppressed: u64,
    opened_at:  SystemTime,
    window:     Duration,
}

impl Summary {
    /// The summary's record: the suppressed refusals' event, at step [`SUMMARY`], naming
    /// the key's address and tenant and the window.
    pub(super) fn entry(&self) -> AuditEntry {
        let opened = fraiseql_time::jiff::Timestamp::try_from(self.opened_at)
            .map_or_default(|at| at.to_string());
        let seconds = self.window.as_secs().to_string();
        AuditEntry {
            event_type:    match self.key.kind {
                Kind::AuthFailure => AuditEventType::AuthFailure,
                Kind::AdmissionRefused => AuditEventType::AdmissionRefused,
                Kind::AuthorizationDenied => AuditEventType::AuthorizationDenied,
            },
            secret_type:   SecretType::JwtToken,
            subject:       None,
            operation:     SUMMARY.to_owned(),
            success:       false,
            error_message: Some(format!("{} refusals suppressed", self.suppressed)),
            context:       Some(super::context(&[
                ("peer_ip", Some(&self.key.address)),
                ("tenant", self.key.tenant.as_deref()),
                ("window_start", Some(&opened)),
                ("window_seconds", Some(&seconds)),
            ])),
            chain_hash:    None,
        }
    }
}

/// Whether a refusal is written, and the summaries to write before it.
#[derive(Debug, Default)]
pub(super) struct Verdict {
    /// Write the refusal's own record.
    pub(super) write:     bool,
    /// Summaries of windows this refusal closed or keys it made room for.
    pub(super) summaries: Vec<Summary>,
}

/// The windows of every key refused recently.
#[derive(Debug)]
pub(super) struct Limiter {
    settings: RefusalRecords,
    cap:      usize,
    windows:  HashMap<Key, Window>,
    /// Each key by when it was last refused, so the least recent is found first.
    by_use:   BTreeMap<u64, Key>,
    clock:    u64,
}

impl Limiter {
    pub(super) fn new(settings: RefusalRecords, cap: usize) -> Self {
        Self {
            settings,
            cap,
            windows: HashMap::new(),
            by_use: BTreeMap::new(),
            clock: 0,
        }
    }

    pub(super) const fn settings(&self) -> RefusalRecords {
        self.settings
    }

    pub(super) const fn set(&mut self, settings: RefusalRecords) {
        self.settings = settings;
    }

    /// Count a refusal under `key` at `now`, `None` for a refusal that is not counted (a
    /// denial).
    pub(super) fn admit(&mut self, key: Option<Key>, now: Instant, at: SystemTime) -> Verdict {
        if !self.settings.enabled {
            return Verdict::default();
        }
        let Some(key) = key else {
            return Verdict {
                write:     true,
                summaries: Vec::new(),
            };
        };
        self.clock += 1;
        let used = self.clock;
        let RefusalRecords {
            per_window, window, ..
        } = self.settings;
        let mut summaries = Vec::new();
        if let Some(open) = self.windows.get_mut(&key) {
            self.by_use.remove(&open.used);
            self.by_use.insert(used, key.clone());
            open.used = used;
            if now.saturating_duration_since(open.opened) >= window {
                summaries.extend(summary(&key, open, window));
                *open = Window {
                    opened: now,
                    opened_at: at,
                    written: 0,
                    suppressed: 0,
                    used,
                };
            }
            let write = open.written < per_window.get();
            if write {
                open.written += 1;
            } else {
                open.suppressed += 1;
                if let Some(counter) = suppressed_counter(key.kind) {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            }
            return Verdict { write, summaries };
        }
        if self.windows.len() >= self.cap {
            if let Some((_, oldest)) = self.by_use.pop_first() {
                if let Some(dropped) = self.windows.remove(&oldest) {
                    summaries.extend(summary(&oldest, &dropped, window));
                }
            }
        }
        self.by_use.insert(used, key.clone());
        self.windows.insert(
            key,
            Window {
                opened: now,
                opened_at: at,
                written: 1,
                suppressed: 0,
                used,
            },
        );
        Verdict {
            write: true,
            summaries,
        }
    }

    /// Drop every key whose window closed by `now`, and the summaries of those that
    /// suppressed a refusal.
    #[allow(clippy::needless_collect)] // Reason: `drop_key` changes the map the keys are read from.
    pub(super) fn sweep(&mut self, now: Instant) -> Vec<Summary> {
        let window = self.settings.window;
        let closed: Vec<Key> = self
            .windows
            .iter()
            .filter(|(_, open)| now.saturating_duration_since(open.opened) >= window)
            .map(|(key, _)| key.clone())
            .collect();
        closed.into_iter().filter_map(|key| self.drop_key(&key)).collect()
    }

    /// Drop every key, and the summaries of those that suppressed a refusal.
    #[allow(clippy::needless_collect)] // Reason: `drop_key` changes the map the keys are read from.
    pub(super) fn drain(&mut self) -> Vec<Summary> {
        let keys: Vec<Key> = self.windows.keys().cloned().collect();
        keys.into_iter().filter_map(|key| self.drop_key(&key)).collect()
    }

    fn drop_key(&mut self, key: &Key) -> Option<Summary> {
        let open = self.windows.remove(key)?;
        self.by_use.remove(&open.used);
        summary(key, &open, self.settings.window)
    }
}

/// The summary of `open`, `None` when it suppressed nothing.
fn summary(key: &Key, open: &Window, window: Duration) -> Option<Summary> {
    (open.suppressed > 0).then(|| Summary {
        key: key.clone(),
        suppressed: open.suppressed,
        opened_at: open.opened_at,
        window,
    })
}

static AUTH_FAILURES_SUPPRESSED: AtomicU64 = AtomicU64::new(0);
static ADMISSIONS_SUPPRESSED: AtomicU64 = AtomicU64::new(0);

const fn suppressed_counter(kind: Kind) -> Option<&'static AtomicU64> {
    match kind {
        Kind::AuthFailure => Some(&AUTH_FAILURES_SUPPRESSED),
        Kind::AdmissionRefused => Some(&ADMISSIONS_SUPPRESSED),
        Kind::AuthorizationDenied => None,
    }
}

/// The records of refused requests this process did not write, by event type, as
/// `/metrics` lists them: `fraiseql_audit_records_suppressed_total{event_type}`.
#[must_use]
pub fn audit_records_suppressed_total() -> [(&'static str, u64); 2] {
    [
        (
            AuditEventType::AuthFailure.as_str(),
            AUTH_FAILURES_SUPPRESSED.load(Ordering::Relaxed),
        ),
        (
            AuditEventType::AdmissionRefused.as_str(),
            ADMISSIONS_SUPPRESSED.load(Ordering::Relaxed),
        ),
    ]
}

/// The process's limiter. Each unit test runs on its own thread with its own, as the
/// records it captures are its own.
#[cfg(not(test))]
static LIMITER: std::sync::LazyLock<std::sync::Mutex<Limiter>> = std::sync::LazyLock::new(|| {
    std::sync::Mutex::new(Limiter::new(RefusalRecords::default(), KEY_CAP))
});

#[cfg(not(test))]
fn with<R>(f: impl FnOnce(&mut Limiter) -> R) -> R {
    // A panic while counting leaves the counts usable.
    f(&mut LIMITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

#[cfg(test)]
thread_local! {
    static LIMITER: std::cell::RefCell<Limiter> =
        std::cell::RefCell::new(Limiter::new(RefusalRecords::default(), KEY_CAP));
}

#[cfg(test)]
fn with<R>(f: impl FnOnce(&mut Limiter) -> R) -> R {
    LIMITER.with(|limiter| f(&mut limiter.borrow_mut()))
}

/// Record refused requests as `settings` says, for the whole process: the server's schema
/// sets it when the server is built.
pub fn configure(settings: RefusalRecords) {
    with(|limiter| limiter.set(settings));
}

/// How refused requests are recorded in this process.
#[must_use]
pub fn settings() -> RefusalRecords {
    with(|limiter| limiter.settings())
}

/// Count a refusal of `kind` of a request from `origin`, which named `requested`.
pub(super) fn admit(kind: Kind, origin: &Origin, requested: Option<&str>) -> Verdict {
    let key = Key::of(kind, origin, requested);
    let (now, at) = (Instant::now(), SystemTime::now());
    with(|limiter| limiter.admit(key, now, at))
}

/// Write the summaries of the windows that have closed.
pub fn sweep() {
    let now = Instant::now();
    write_summaries(with(|limiter| limiter.sweep(now)));
}

/// Write every pending summary: on a graceful shutdown.
pub fn flush() {
    write_summaries(with(Limiter::drain));
}

pub(super) fn write_summaries(summaries: Vec<Summary>) {
    for summary in summaries {
        super::log(summary.entry());
    }
}

/// Sweep closed windows once a window, on the server's lifecycle tasks.
pub fn spawn_sweeper(tasks: &mut tokio::task::JoinSet<()>) {
    let period = settings().window;
    tasks.spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            sweep();
        }
    });
}

/// Warn, once as tenant `tenant` loads, when its schema records refused requests
/// differently from the server's.
///
/// The server's settings apply to every request; the tenant's `audit_logging_enabled`
/// switches only its own mutation records.
pub fn note_tenant_settings(tenant: &str, schema: &CompiledSchema) {
    let theirs = RefusalRecords::from_schema(schema);
    let ours = settings();
    if theirs != ours {
        tracing::warn!(
            tenant,
            server = ?ours,
            tenant_schema = ?theirs,
            "This tenant's [security.enterprise] records refused requests differently from \
             the server's schema. The server's settings apply to every request; the tenant's \
             audit_logging_enabled applies to its mutation records only."
        );
    }
}

#[cfg(test)]
#[path = "limiter_tests.rs"]
mod tests;
