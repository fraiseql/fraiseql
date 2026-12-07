//! The tenant a stored object belongs to.
//!
//! Objects are scoped to their tenant: the same `(bucket, key)` in two tenants is two
//! objects, with two metadata rows and two backend keys. The server resolves a request's
//! tenant before any storage handler runs and hands it to the router as a request
//! extension; a handler reached without one answers `500` rather than guess, so a router
//! mounted without tenant admission serves nothing.
//!
//! The default tenant (no tenant key) keeps the backend key `{bucket}/{key}` every object
//! had before objects were scoped. A named tenant's objects live under
//! `.fraiseql-tenants/{tenant}/{bucket}/{key}`: the first segment is a reserved bucket
//! name ([`RESERVED_BUCKET_NAMES`](crate::config::RESERVED_BUCKET_NAMES)), and a tenant
//! key is `[A-Za-z0-9_]+`, so no tenant's backend key is ever another tenant's, or the
//! default tenant's.

use fraiseql_error::{FileError, FraiseQLError};

/// The first backend key segment of every named tenant's objects.
pub const TENANT_PREFIX: &str = ".fraiseql-tenants";

/// The longest tenant key an object can be scoped to.
const MAX_TENANT_KEY_LEN: usize = 128;

/// The tenant a storage request's objects belong to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ObjectTenant(Option<String>);

impl ObjectTenant {
    /// The default tenant: a request that resolved to no tenant.
    #[must_use]
    pub const fn default_tenant() -> Self {
        Self(None)
    }

    /// The tenant `key` names; `None` is the default tenant.
    ///
    /// # Errors
    ///
    /// `FraiseQLError::File` (an invalid key) for a key that is empty, longer than 128
    /// bytes, or not `[A-Za-z0-9_]+`: a tenant key becomes a backend key segment.
    pub fn new(key: Option<&str>) -> Result<Self, FraiseQLError> {
        let Some(key) = key else {
            return Ok(Self::default_tenant());
        };
        if key.is_empty()
            || key.len() > MAX_TENANT_KEY_LEN
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(FraiseQLError::File(FileError::InvalidKey {
                message: "A tenant key scoping stored objects must be [A-Za-z0-9_]+, at most 128 \
                          bytes"
                    .to_string(),
            }));
        }
        Ok(Self(Some(key.to_string())))
    }

    /// The tenant a metadata row's `tenant_key` column names.
    pub(crate) const fn stored(key: Option<String>) -> Self {
        Self(key)
    }

    /// The tenant's key, `None` for the default tenant: the value of the metadata
    /// tables' `tenant_key` column.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// The backend key of `key` in `bucket`, in this tenant.
    ///
    /// Buckets are an isolation boundary (#336): two objects with the same key in
    /// different buckets map to distinct backend keys, because the object store is one
    /// shared backing store. Tenants are a second one, outside the bucket segment.
    #[must_use]
    pub fn backend_key(&self, bucket: &str, key: &str) -> String {
        match &self.0 {
            None => format!("{bucket}/{key}"),
            Some(tenant) => format!("{TENANT_PREFIX}/{tenant}/{bucket}/{key}"),
        }
    }
}

/// Another tenant holds the object a request asked for, which its own tenant does not.
///
/// A storage handler answers such a request exactly as one for a key no tenant holds, and
/// attaches this to the response for the server to record. It names the owner only in
/// the response's extensions, never in its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnotherTenants {
    /// The tenant holding the object.
    pub owner: ObjectTenant,
    /// The handler that answered: `read`, `delete`, `presign`, `render` or `metadata`.
    pub step:  &'static str,
}

#[cfg(test)]
#[path = "tenant_tests.rs"]
mod tests;
