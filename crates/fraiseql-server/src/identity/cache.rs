//! In-memory cache for resolved identities (DESIGN §6) — one policy, reused by
//! every profile instance.
//!
//! Evolved from #242's per-`sub` TTL map in two ways the design requires:
//!
//! - **Key = the ordered bound-`$param` tuple**, not bare `sub` (amendment A). `sub` is unique only
//!   *per issuer*, and FraiseQL speaks multi-IdP; keying on the bound parameters makes cache
//!   correctness exactly track the query's `WHERE` clause (a multi-issuer app binds `$iss`), and
//!   closes the same-`sub`-different-`$email` staleness case for free. The key is computed by the
//!   resolver from `BoundQuery::binds`.
//! - **Positive *and* negative TTL.** A `Resolved` outcome is cached for `cache_ttl_secs`; a
//!   `Denied` outcome for a short `negative_ttl_secs` (so a freshly provisioned actor goes live
//!   quickly). An `Unavailable` outcome is **never** cached — a transient blip must not pin a
//!   denial.
//!
//! Each entry also records its `sub` so `flush(sub)` can evict every entry for a
//! subject on revoke/provision, independent of which parameters the query binds.
//!
//! A flush also outruns a resolution already in flight: each flush moves the cache to a
//! new [`Generation`], and an outcome read under an earlier one is not inserted.

use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use dashmap::DashMap;

use super::failure::{DenyReason, ResolvedIdentity};

/// A cacheable resolution outcome. `Unavailable` is deliberately absent: transient
/// failures are never cached (DESIGN §5.3).
#[derive(Clone)]
pub(super) enum CachedOutcome {
    /// A resolved identity (renamed enriched fields and roles), cached positively.
    Resolved(ResolvedIdentity),
    /// A permanent denial, cached negatively for a short TTL.
    Denied(DenyReason),
}

/// One cache entry: an outcome, its owning subject (for `flush(sub)`), and an
/// absolute expiry instant.
struct CacheEntry {
    outcome:    CachedOutcome,
    sub:        String,
    expires_at: Instant,
}

/// The cache's state as of a flush: an outcome read under one generation is inserted only
/// while no flush has run since.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Generation(u64);

/// Identity-resolution cache, keyed by the serialized bound-`$param` tuple.
#[derive(Default)]
pub(super) struct IdentityCache {
    entries:    DashMap<String, CacheEntry>,
    /// Moved by every flush. Held while an insert compares against it and while a flush
    /// moves it and evicts, so no insert lands between a flush's move and its eviction.
    generation: Mutex<u64>,
}

impl IdentityCache {
    /// Create an empty cache.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Return a cached outcome if one exists for `key` and has not expired.
    ///
    /// An expired entry is evicted as a side effect before returning `None`.
    pub(super) fn get(&self, key: &str) -> Option<CachedOutcome> {
        let entry = self.entries.get(key)?;
        if Instant::now() < entry.expires_at {
            Some(entry.outcome.clone())
        } else {
            // Release the read guard before removing to avoid a self-deadlock.
            drop(entry);
            self.entries.remove(key);
            None
        }
    }

    /// The current generation: read it before reading the outcome to insert.
    pub(super) fn generation(&self) -> Generation {
        Generation(*self.generation.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Insert an outcome for `key` (owned by `sub`) with the given TTL, read under
    /// `generation`. Nothing is inserted when a flush has run since: the outcome may be
    /// the one the flush was for.
    pub(super) fn insert(
        &self,
        generation: Generation,
        key: String,
        sub: String,
        outcome: CachedOutcome,
        ttl: Duration,
    ) {
        let current = self.generation.lock().unwrap_or_else(PoisonError::into_inner);
        if Generation(*current) != generation {
            return;
        }
        self.entries.insert(
            key,
            CacheEntry {
                outcome,
                sub,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    /// Evict every entry belonging to `sub` (DESIGN §6), and every outcome still being
    /// read. Rare/admin — the sweep is fine. Propagates a grant or a removal for a subject
    /// instantly.
    pub(super) fn flush(&self, sub: &str) {
        let mut generation = self.generation.lock().unwrap_or_else(PoisonError::into_inner);
        *generation += 1;
        self.entries.retain(|_key, entry| entry.sub != sub);
    }

    /// Evict all entries, and every outcome still being read.
    pub(super) fn flush_all(&self) {
        let mut generation = self.generation.lock().unwrap_or_else(PoisonError::into_inner);
        *generation += 1;
        self.entries.clear();
    }

    /// Number of live (not-yet-swept) entries. Test-only visibility into the map.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}
