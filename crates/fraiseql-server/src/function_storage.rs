//! The object store a dispatched function reaches: the storage service, under the
//! invocation's identity.
//!
//! A function stores and fetches objects through
//! [`StorageState::put_object`](fraiseql_storage::StorageState::put_object) and
//! [`get_object`](fraiseql_storage::StorageState::get_object), the service the storage
//! API's own doors wrap, so it meets every rule a request does: the bucket's write and
//! read rules, the owner-or-admin rule on an overwrite, the bucket's size and content
//! types, and the tenant every object is scoped to.
//!
//! **Who it acts as.** The invocation's identity: the caller whose write triggered an
//! `after:mutation` function, else the function's `run_as` identity, which a scheduled
//! function always runs as. The object's owner is that identity's subject: the caller,
//! the `run_as` `user_id`, else `system_job:<function>`.
//!
//! **Which tenant.** An identity pinned to a tenant stores and reads in that tenant, and a
//! guest naming any tenant, its own included, is refused. An unpinned identity on a
//! dispatch a tenant's write triggered counts as pinned to that tenant, as its query bridge
//! does. An unpinned identity with nothing triggering it stores in the default tenant
//! unless the guest names one. A named tenant must be a valid tenant key, and, under the
//! tenancy runtime, registered and active, as admission requires of a request.

use std::sync::{Arc, OnceLock};

use fraiseql_core::security::{ActorType, SecurityContext};
use fraiseql_error::{FraiseQLError, Result};
use fraiseql_functions::host::live::storage::FunctionStorage;
use fraiseql_storage::{ObjectTenant, PutObject, StorageRefusal, StorageState, StorageUser};

use crate::query_bridge::{ExecutorSource, WeakExecutorSource};

/// The message a missing object and one the identity may not read share.
const NOT_VISIBLE: &str = "no object the function may read";

/// The storage service, held for the dispatched functions of one server.
pub struct FunctionStorageService {
    state:   StorageState,
    /// Where a named tenant is checked against the registry. Bound once the `AppState`
    /// owning it exists, and held weakly, as the dispatch observer holds its executor.
    tenants: OnceLock<WeakExecutorSource>,
}

impl FunctionStorageService {
    /// The service over `state`. Until [`bind_tenants`](Self::bind_tenants), a named
    /// tenant is refused.
    #[must_use]
    pub const fn new(state: StorageState) -> Self {
        Self {
            state,
            tenants: OnceLock::new(),
        }
    }

    /// Check named tenants against `source`'s registry. The first binding wins.
    pub fn bind_tenants(&self, source: &ExecutorSource) {
        let _ = self.tenants.set(source.downgrade());
    }

    /// Whether named tenants are checked against a registry that is still alive.
    #[cfg(test)]
    pub(crate) fn is_bound(&self) -> bool {
        self.tenants.get().and_then(WeakExecutorSource::upgrade).is_some()
    }

    /// The store one invocation reaches, acting as `identity`, on a dispatch `triggering`
    /// tenant's write caused, if one did. `None` refuses every call: there is no one to
    /// act as.
    #[must_use]
    pub fn for_invocation(
        self: &Arc<Self>,
        identity: Option<&SecurityContext>,
        triggering: Option<&str>,
    ) -> Arc<dyn FunctionStorage> {
        Arc::new(InvocationStorage {
            service: Arc::clone(self),
            acting:  identity.map(|identity| Acting {
                user:  storage_user(identity),
                scope: scope_of(identity, triggering),
            }),
        })
    }

    /// The object tenant a call by `scope` naming `requested` is in.
    fn object_tenant(
        &self,
        op: &str,
        scope: &TenantScope,
        requested: Option<&str>,
    ) -> Result<ObjectTenant> {
        let key = match (scope, requested) {
            (TenantScope::Pinned(_), Some(_)) => {
                return Err(FraiseQLError::Authorization {
                    message:  format!(
                        "{op} cannot name a tenant: this function's identity is scoped to one, \
                         and stores and reads only there"
                    ),
                    action:   Some(op.to_owned()),
                    resource: None,
                });
            },
            (TenantScope::Pinned(tenant), None) => Some(tenant.as_str()),
            (TenantScope::Global, requested) => requested,
        };
        let tenant =
            ObjectTenant::new(key).map_err(|e| FraiseQLError::validation(e.to_string()))?;
        if let Some(key) = tenant.key() {
            let source =
                self.tenants.get().and_then(WeakExecutorSource::upgrade).ok_or_else(|| {
                    FraiseQLError::ServiceUnavailable {
                        message:     format!("{op}: the tenant registry is not available"),
                        retry_after: None,
                    }
                })?;
            // Refuses an unregistered tenant and a suspended one, as admission does; with
            // the tenancy runtime off there is no registry, and any tenant key is valid.
            source.executor_for(Some(key))?;
        }
        Ok(tenant)
    }
}

/// Which tenants an identity's calls may be in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TenantScope {
    /// Only this one, and the guest may not name a tenant.
    Pinned(String),
    /// The default tenant, or the one the guest names.
    Global,
}

/// The scope of `identity` on a dispatch `triggering` tenant's write caused.
///
/// The identity's own tenant pins it. An unpinned identity is narrowed to the triggering
/// tenant, as its query bridge is: this narrows, and never widens, what it may reach.
fn scope_of(identity: &SecurityContext, triggering: Option<&str>) -> TenantScope {
    match identity.tenant_id.as_ref().map(|t| t.0.as_str()).or(triggering) {
        Some(tenant) => TenantScope::Pinned(tenant.to_owned()),
        None => TenantScope::Global,
    }
}

/// The storage user `identity` acts as.
///
/// Its roles are the identity's scopes, as a request's are. Its owner is its subject: a
/// `run_as` `user_id` where a background identity presents one, else its id. It carries no
/// token claims, so a rule requiring a claim refuses it.
fn storage_user(identity: &SecurityContext) -> StorageUser {
    let subject = (identity.actor_type() == ActorType::SystemJob)
        .then(|| identity.attributes.get("sub").and_then(serde_json::Value::as_str))
        .flatten();
    StorageUser {
        user_id: Some(subject.map_or_else(|| identity.user_id.to_string(), str::to_owned)),
        roles:   identity.scopes.clone(),
        claims:  fraiseql_storage::ClaimValues::new(),
    }
}

/// Who one invocation acts as.
struct Acting {
    user:  StorageUser,
    scope: TenantScope,
}

/// The store of one invocation.
struct InvocationStorage {
    service: Arc<FunctionStorageService>,
    acting:  Option<Acting>,
}

impl InvocationStorage {
    /// Who this invocation acts as, and the object tenant of a call naming `requested`.
    fn admit(&self, op: &str, requested: Option<&str>) -> Result<(&StorageUser, ObjectTenant)> {
        let acting = self.acting.as_ref().ok_or_else(|| FraiseQLError::Authorization {
            message:  format!("{op} needs an identity, and this invocation has none"),
            action:   Some(op.to_owned()),
            resource: None,
        })?;
        let tenant = self.service.object_tenant(op, &acting.scope, requested)?;
        Ok((&acting.user, tenant))
    }
}

impl FunctionStorage for InvocationStorage {
    fn get(
        &self,
        bucket: &str,
        key: &str,
        tenant: Option<&str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>> {
        let bucket = bucket.to_owned();
        let key = key.to_owned();
        let tenant = tenant.map(str::to_owned);
        Box::pin(async move {
            let (user, tenant) = self.admit("storage_get", tenant.as_deref())?;
            self.service
                .state
                .get_object(&tenant, user, &bucket, &key)
                .await
                .map(|object| object.data)
                .map_err(|refusal| refusal_error("storage_get", refusal))
        })
    }

    fn put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
        tenant: Option<&str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
        let bucket = bucket.to_owned();
        let key = key.to_owned();
        let body = body.to_vec();
        let content_type = content_type.to_owned();
        let tenant = tenant.map(str::to_owned);
        Box::pin(async move {
            let (user, tenant) = self.admit("storage_put", tenant.as_deref())?;
            let put = PutObject {
                bucket:       &bucket,
                key:          &key,
                body:         &body,
                content_type: &content_type,
                metadata:     None,
            };
            self.service
                .state
                .put_object(&tenant, user, put)
                .await
                .map(drop)
                .map_err(|refusal| refusal_error("storage_put", refusal))
        })
    }
}

/// The error a guest sees for `op`'s `refusal`.
///
/// What the request got wrong is `Validation`, what the identity may not do is
/// `Authorization`, and a missing object and one the identity may not read are one
/// `NotFound`, so neither tells the guest which it was.
fn refusal_error(op: &str, refusal: StorageRefusal) -> FraiseQLError {
    match refusal {
        StorageRefusal::InvalidKey(e) => FraiseQLError::validation(format!("{op}: {e}")),
        StorageRefusal::BucketNotFound => {
            FraiseQLError::validation(format!("{op}: no bucket of that name is configured"))
        },
        StorageRefusal::InvalidMetadata(message) => {
            FraiseQLError::validation(format!("{op}: {message}"))
        },
        StorageRefusal::TooLarge { size, max_bytes } => FraiseQLError::validation(format!(
            "{op}: the object is {size} bytes, and the bucket takes at most {max_bytes}"
        )),
        StorageRefusal::MimeTypeRejected => {
            FraiseQLError::validation(format!("{op}: the bucket does not take that content type"))
        },
        StorageRefusal::Unauthenticated
        | StorageRefusal::Forbidden
        | StorageRefusal::MetadataNotGranted => FraiseQLError::Authorization {
            message:  format!(
                "{op}: this function's identity may not {} that object",
                if op == "storage_get" { "read" } else { "write" }
            ),
            action:   Some(op.to_owned()),
            resource: None,
        },
        StorageRefusal::NotFound { .. } => FraiseQLError::not_found("object", NOT_VISIBLE),
        StorageRefusal::Backend(e) => e,
        // `StorageRefusal` is non-exhaustive: a refusal added later is still a refusal.
        _ => FraiseQLError::Authorization {
            message:  format!("{op}: refused"),
            action:   Some(op.to_owned()),
            resource: None,
        },
    }
}

#[cfg(test)]
#[path = "function_storage_tests.rs"]
mod tests;
