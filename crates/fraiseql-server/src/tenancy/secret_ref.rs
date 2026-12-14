//! Which secret a stored tenant may name: its own slot under the operator's prefix.
//!
//! A persisted tenant stores a reference into the server's secrets backend, never a
//! credential. The server resolves that reference with its own access to the backend, so
//! a registration that could name any reference could name the server's own database URL
//! or another tenant's. The operator sets `secret_ref_prefix`, and a tenant may name only
//! `<prefix>/<key>/primary` for its own pool and `<prefix>/<key>/replica/<n>` for a read
//! replica.
//!
//! Every slot is a leaf under `<prefix>/<key>/`, and none is a prefix of another, so a
//! backend that stores each secret at a path, such as the file backend, can hold a
//! tenant's primary and its replicas at once.
//!
//! A reference is compared one path segment at a time, so `fraiseql/tenants2/acme` is not
//! under `fraiseql/tenants`, and `acme2` is not `acme`. An empty segment, `.` and `..` are
//! refused wherever they appear: a backend may normalise them into a different path.

use std::fmt;

/// Which of a tenant's secrets a reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSlot {
    /// `<prefix>/<key>/primary`: the tenant's primary pool.
    Primary,
    /// `<prefix>/<key>/replica/<n>`: its read replica `n`.
    Replica(u32),
}

/// Why a reference is not one the tenant may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRefRefusal {
    /// A segment is empty: a leading, trailing or doubled `/`.
    EmptySegment,
    /// A segment is `.` or `..`.
    DotSegment,
    /// The reference does not start with every segment of the prefix.
    OutsidePrefix,
    /// The segment after the prefix is not the tenant's key.
    OtherTenant,
    /// What follows `<key>` is not `primary` or `replica/<n>`.
    NotASlot,
    /// The replica index is not a decimal number without a sign or a leading zero.
    ReplicaIndex,
}

impl fmt::Display for SecretRefRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptySegment => "it has an empty path segment",
            Self::DotSegment => "it has a `.` or `..` path segment",
            Self::OutsidePrefix => "it is not under secret_ref_prefix",
            Self::OtherTenant => "the segment after secret_ref_prefix is not this tenant's key",
            Self::NotASlot => "after the tenant's key, only `primary` or `replica/<n>` may follow",
            Self::ReplicaIndex => "the replica index is not a plain decimal number",
        })
    }
}

/// `[tenancy.persistence] secret_ref_prefix`, checked once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRefScope {
    prefix: Vec<String>,
}

impl SecretRefScope {
    /// The scope `prefix` names.
    ///
    /// # Errors
    ///
    /// Returns a message when the prefix is empty or has an empty, `.` or `..` segment.
    pub fn new(prefix: &str) -> Result<Self, String> {
        let prefix: Vec<&str> = prefix.split('/').collect();
        if let Err(refusal) = plain_segments(&prefix) {
            return Err(format!("[tenancy.persistence] secret_ref_prefix is refused: {refusal}"));
        }
        Ok(Self {
            prefix: prefix.into_iter().map(str::to_string).collect(),
        })
    }

    /// Which of `key`'s slots `reference` names.
    ///
    /// # Errors
    ///
    /// The [`SecretRefRefusal`] that rules it out.
    pub fn slot(&self, key: &str, reference: &str) -> Result<SecretSlot, SecretRefRefusal> {
        let segments: Vec<&str> = reference.split('/').collect();
        plain_segments(&segments)?;
        let under = segments.len() >= self.prefix.len()
            && segments.iter().zip(&self.prefix).all(|(segment, own)| segment == own);
        if !under {
            return Err(SecretRefRefusal::OutsidePrefix);
        }
        let rest = &segments[self.prefix.len()..];
        match rest {
            [own, "primary"] if *own == key => Ok(SecretSlot::Primary),
            [own, "replica", index] if *own == key => replica_index(index),
            [own, ..] if *own == key => Err(SecretRefRefusal::NotASlot),
            _ => Err(SecretRefRefusal::OtherTenant),
        }
    }
}

/// Refuse an empty, `.` or `..` segment.
fn plain_segments(segments: &[&str]) -> Result<(), SecretRefRefusal> {
    if segments.iter().any(|s| s.is_empty()) {
        return Err(SecretRefRefusal::EmptySegment);
    }
    if segments.iter().any(|s| matches!(*s, "." | "..")) {
        return Err(SecretRefRefusal::DotSegment);
    }
    Ok(())
}

/// A replica index: ASCII digits, no sign, no leading zero, within `u32`.
fn replica_index(index: &str) -> Result<SecretSlot, SecretRefRefusal> {
    let plain =
        index.bytes().all(|b| b.is_ascii_digit()) && (index == "0" || !index.starts_with('0'));
    if !plain {
        return Err(SecretRefRefusal::ReplicaIndex);
    }
    index
        .parse()
        .map(SecretSlot::Replica)
        .map_err(|_| SecretRefRefusal::ReplicaIndex)
}

#[cfg(test)]
#[path = "secret_ref_tests.rs"]
mod tests;
