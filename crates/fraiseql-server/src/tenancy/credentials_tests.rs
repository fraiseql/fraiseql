//! A stored tenant's `connection_ref` resolves only from its own slots, and nothing it
//! answers repeats a resolved URL.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;

use super::{ResolveError, TenantSecretResolver};
use crate::{
    secrets_manager::{
        EnvBackend, FileBackend, Secret, SecretsBackend, SecretsError, SecretsManager,
    },
    tenancy::{connection_ref::TenantConnectionRef, secret_ref::SecretRefScope},
};

const PRIMARY: &str = "postgres://acme:hunter2@db.internal/acme";
const REPLICA_0: &str = "postgres://acme:hunter2@replica0.internal/acme";
const REPLICA_1: &str = "postgres://acme:hunter2@replica1.internal/acme";

/// A path-style backend holding acme's primary and two replicas, and globex's primary,
/// under `fraiseql/tenants`.
struct Backend {
    secrets: Mutex<HashMap<String, String>>,
}

#[async_trait]
impl SecretsBackend for Backend {
    fn name(&self) -> &'static str {
        "vault"
    }

    async fn health_check(&self) -> Result<(), SecretsError> {
        Ok(())
    }

    async fn get_secret(&self, name: &str) -> Result<Secret, SecretsError> {
        self.secrets
            .lock()
            .unwrap()
            .get(name)
            .map(|value| Secret::new(value.clone()))
            .ok_or_else(|| SecretsError::NotFound(format!("{name} at vault.internal")))
    }

    async fn get_secret_with_expiry(
        &self,
        name: &str,
    ) -> Result<(Secret, fraiseql_time::Timestamp), SecretsError> {
        Ok((self.get_secret(name).await?, fraiseql_time::Timestamp::now()))
    }

    async fn rotate_secret(&self, name: &str) -> Result<Secret, SecretsError> {
        self.get_secret(name).await
    }
}

impl Backend {
    fn new() -> Arc<Self> {
        let secrets = [
            ("fraiseql/tenants/acme/primary", PRIMARY),
            ("fraiseql/tenants/acme/replica/0", REPLICA_0),
            ("fraiseql/tenants/acme/replica/1", REPLICA_1),
            (
                "fraiseql/tenants/globex/primary",
                "postgres://globex:hunter2@db.internal/globex",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        Arc::new(Self {
            secrets: Mutex::new(secrets),
        })
    }

    fn resolver(self: &Arc<Self>) -> TenantSecretResolver {
        let manager = SecretsManager::new(self.clone());
        TenantSecretResolver::new(
            SecretRefScope::new("fraiseql/tenants").unwrap(),
            Arc::new(manager),
        )
        .unwrap()
    }
}

fn connection(primary: &str, replicas: &[&str]) -> TenantConnectionRef {
    serde_json::from_value(serde_json::json!({
        "secret_ref": primary,
        "read_replica_secret_refs": replicas,
    }))
    .unwrap()
}

async fn refusal(primary: &str, replicas: &[&str]) -> String {
    let backend = Backend::new();
    match backend.resolver().resolve("acme", &connection(primary, replicas)).await {
        Err(ResolveError::Refused(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn its_own_slots_resolve_to_the_pool() {
    let backend = Backend::new();
    let mut named = connection(
        "fraiseql/tenants/acme/primary",
        &[
            "fraiseql/tenants/acme/replica/0",
            "fraiseql/tenants/acme/replica/1",
        ],
    );
    named.max_connections = 4;
    named.connect_timeout_secs = 7;
    named.idle_timeout_secs = 60;

    let pool = backend.resolver().resolve("acme", &named).await.unwrap();

    assert_eq!(pool.connection_string, PRIMARY);
    assert_eq!(pool.read_replica_urls, [REPLICA_0, REPLICA_1]);
    assert_eq!(
        (pool.max_connections, pool.connect_timeout_secs, pool.idle_timeout_secs),
        (4, 7, 60)
    );
    assert!(pool.search_path.is_none(), "the factory derives the search path");
}

#[tokio::test]
async fn the_pool_sizes_default_as_for_a_connection() {
    let backend = Backend::new();
    let pool = backend
        .resolver()
        .resolve("acme", &connection("fraiseql/tenants/acme/primary", &[]))
        .await
        .unwrap();
    assert_eq!(
        (pool.max_connections, pool.connect_timeout_secs, pool.idle_timeout_secs),
        (10, 5, 300)
    );
}

#[tokio::test]
async fn another_tenants_secret_is_refused_though_it_exists() {
    let message = refusal("fraiseql/tenants/globex/primary", &[]).await;
    assert!(message.contains("`connection_ref.secret_ref` is refused"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
}

#[tokio::test]
async fn a_replica_slot_is_refused_as_the_primary() {
    let message = refusal("fraiseql/tenants/acme/replica/0", &[]).await;
    assert!(message.contains("`connection_ref.secret_ref`"), "{message}");
    assert!(message.contains("primary slot"), "{message}");
}

#[tokio::test]
async fn a_replica_out_of_order_is_refused() {
    let message =
        refusal("fraiseql/tenants/acme/primary", &["fraiseql/tenants/acme/replica/1"]).await;
    assert!(message.contains("`connection_ref.read_replica_secret_refs[0]`"), "{message}");
    assert!(message.contains("replica/0"), "{message}");
}

#[tokio::test]
async fn the_primary_slot_is_refused_as_a_replica() {
    let message =
        refusal("fraiseql/tenants/acme/primary", &["fraiseql/tenants/acme/primary"]).await;
    assert!(message.contains("`connection_ref.read_replica_secret_refs[0]`"), "{message}");
}

#[tokio::test]
async fn a_replica_outside_the_prefix_is_refused() {
    let message = refusal(
        "fraiseql/tenants/acme/primary",
        &[
            "fraiseql/tenants/acme/replica/0",
            "fraiseql/tenants/globex/primary",
        ],
    )
    .await;
    assert!(message.contains("`connection_ref.read_replica_secret_refs[1]`"), "{message}");
}

#[tokio::test]
async fn a_missing_secret_is_unavailable_and_repeats_no_resolved_url() {
    let backend = Backend::new();
    backend.secrets.lock().unwrap().remove("fraiseql/tenants/acme/replica/1");
    let answer = backend
        .resolver()
        .resolve(
            "acme",
            &connection(
                "fraiseql/tenants/acme/primary",
                &[
                    "fraiseql/tenants/acme/replica/0",
                    "fraiseql/tenants/acme/replica/1",
                ],
            ),
        )
        .await;
    let Err(ResolveError::Unavailable(message)) = answer else {
        panic!("expected the secret to be unavailable, got {answer:?}");
    };
    assert!(message.contains("`connection_ref.read_replica_secret_refs[1]`"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    assert!(
        !message.contains("vault.internal"),
        "the backend's own error stays in the log: {message}"
    );
}

#[test]
fn the_env_backend_is_refused() {
    let manager = SecretsManager::new(Arc::new(EnvBackend::new()));
    let refused = TenantSecretResolver::new(
        SecretRefScope::new("fraiseql/tenants").unwrap(),
        Arc::new(manager),
    )
    .err()
    .expect("the env backend is refused");
    assert!(refused.contains("FRAISEQL_SECRETS_BACKEND=env"), "{refused}");
}

#[test]
fn a_url_in_connection_ref_is_refused() {
    let refused = serde_json::from_value::<TenantConnectionRef>(serde_json::json!({
        "secret_ref": "fraiseql/tenants/acme/primary",
        "connection_string": PRIMARY,
    }))
    .unwrap_err();
    assert!(refused.to_string().contains("connection_string"), "{refused}");
}

/// Every slot is a leaf, so one directory holds a tenant's primary and its replicas.
#[tokio::test]
async fn a_file_backend_resolves_a_primary_and_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let acme = dir.path().join("fraiseql/tenants/acme");
    std::fs::create_dir_all(acme.join("replica")).unwrap();
    std::fs::write(acme.join("primary"), format!("{PRIMARY}\n")).unwrap();
    std::fs::write(acme.join("replica/0"), format!("{REPLICA_0}\n")).unwrap();
    let manager = SecretsManager::new(Arc::new(FileBackend::new(dir.path())));
    let resolver = TenantSecretResolver::new(
        SecretRefScope::new("fraiseql/tenants").unwrap(),
        Arc::new(manager),
    )
    .unwrap();

    let pool = resolver
        .resolve(
            "acme",
            &connection("fraiseql/tenants/acme/primary", &["fraiseql/tenants/acme/replica/0"]),
        )
        .await
        .unwrap();

    assert_eq!(pool.connection_string, PRIMARY);
    assert_eq!(pool.read_replica_urls, [REPLICA_0]);
}
