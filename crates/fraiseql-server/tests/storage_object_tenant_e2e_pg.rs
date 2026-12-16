//! Stored objects are scoped to their tenant.
//!
//! An object belongs to the tenant whose request stored it: the same key in two tenants
//! is two objects, read, listed, overwritten and deleted independently, and each tenant's
//! bytes live under their own backend key. The same subject holding a token for each of
//! two tenants is two callers here, as everywhere else. Within a tenant, ownership and
//! policies apply exactly as before.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops `tenant_pot*` → run `--test-threads=1`.
#![cfg(feature = "auth")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code

mod common;

use std::collections::HashMap;

use fraiseql_cli::commands::compile::{CompileOptions, compile_to_schema};
use fraiseql_core::{
    db::postgres::PostgresAdapter, prelude::DatabaseAdapter as _, schema::CompiledSchema,
};
use fraiseql_server::server_config::{ServerConfig, StorageSectionConfig};
use fraiseql_test_support::issuer::TestIssuer;
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

const ADMIN: &str = "pot-admin-token-at-least-32-characters-long";
/// The storage API's own admin credential, `storage_token`.
const STORAGE_ADMIN: &str = "pot-storage-token-at-least-32-characters";
const TENANT_A: &str = "pota";
const TENANT_B: &str = "potb";
/// One subject, holding a token for each tenant.
const SUBJECT: &str = "u-pot-same";
const BUCKET: &str = "pot";

const TOML: &str = r#"
[project]
name = "pot"
version = "1.0.0"
database_target = "postgresql"

[types.Item]
sql_source = "v_pot_item"
fields.id = { type = "Int" }

[queries.items]
return_type = "Item"
return_array = true
sql_source = "v_pot_item"

[tenancy]
mode = "schema"
tenant_claim = "tenant_id"
"#;

async fn exec(adapter: &PostgresAdapter, sql: &str) {
    let _: Vec<HashMap<String, Value>> =
        adapter.execute_raw_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Each tenant's schema, and the default one, with the view the compiled schema reads;
/// and no object rows left from an earlier run in this bucket.
async fn seed(adapter: &PostgresAdapter) {
    exec(adapter, "DROP VIEW IF EXISTS public.v_pot_item").await;
    exec(adapter, "CREATE VIEW public.v_pot_item AS SELECT 1 AS id, '{}'::jsonb AS data").await;
    for key in [TENANT_A, TENANT_B] {
        exec(adapter, &format!("DROP SCHEMA IF EXISTS tenant_{key} CASCADE")).await;
        exec(adapter, &format!("CREATE SCHEMA tenant_{key}")).await;
        exec(
            adapter,
            &format!(
                "CREATE VIEW tenant_{key}.v_pot_item AS SELECT 1 AS id, '{{}}'::jsonb AS data"
            ),
        )
        .await;
    }
    for table in ["_fraiseql_storage_objects", "_fraiseql_storage_uploads"] {
        exec(
            adapter,
            &format!(
                "DO $$ BEGIN IF to_regclass('{table}') IS NOT NULL THEN \
                 DELETE FROM {table} WHERE bucket = '{BUCKET}'; END IF; END $$"
            ),
        )
        .await;
    }
}

async fn compiled() -> (CompiledSchema, Value) {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("fraiseql.toml");
    std::fs::write(&path, TOML).unwrap();
    let (artifact, _) = compile_to_schema(CompileOptions {
        skip_hash: true,
        ..CompileOptions::new(path.to_str().unwrap())
    })
    .await
    .expect("compile");
    let json = artifact.schema.to_json().unwrap();
    let mut schema = CompiledSchema::from_json(&json, false).unwrap();
    schema.build_indexes();
    (schema, serde_json::from_str(&json).unwrap())
}

/// A private local bucket any authenticated caller may read and write.
fn storage(dir: &std::path::Path) -> HashMap<String, StorageSectionConfig> {
    HashMap::from([(
        BUCKET.to_string(),
        StorageSectionConfig {
            backend:             "local".to_string(),
            path:                Some(dir.to_string_lossy().into_owned()),
            bucket:              None,
            region:              None,
            endpoint:            None,
            project_id:          None,
            account_name:        None,
            access:              Some("private".to_string()),
            max_object_bytes:    Some(4096),
            allowed_mime_types:  None,
            serve_inline:        None,
            policies:            None,
            upload_ttl_secs:     None,
            transform_presets:   None,
            default_resize_mode: None,
            watermark_font:      None,
            link_functions:      None,
            link_max_secs:       None,
        },
    )])
}

struct Rig {
    base:   String,
    http:   reqwest::Client,
    issuer: TestIssuer,
    dir:    tempfile::TempDir,
    _stop:  tokio::sync::oneshot::Sender<()>,
    /// The engine's database, its control role beside it: dropped after the server.
    _db:    common::control::SeparatedDatabase,
}

/// One storage answer: status and body.
type Answer = (u16, String);

impl Rig {
    /// The subject's token for `tenant`.
    fn token(&self, tenant: &str) -> String {
        self.token_of(SUBJECT, tenant)
    }

    fn token_of(&self, sub: &str, tenant: &str) -> String {
        self.issuer.mint(&self.issuer.claims().set("sub", sub).set("tenant_id", tenant))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn object(&self, key: &str) -> String {
        self.url(&format!("/storage/v1/object/{BUCKET}/{key}"))
    }

    async fn send(&self, request: RequestBuilder) -> Answer {
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap_or_default())
    }

    async fn put(&self, token: &str, key: &str, body: &str) -> Answer {
        self.send(
            self.http
                .put(self.object(key))
                .bearer_auth(token)
                .header("content-type", "text/plain")
                .body(body.to_string()),
        )
        .await
    }

    async fn get(&self, token: &str, key: &str) -> Answer {
        self.send(self.http.get(self.object(key)).bearer_auth(token)).await
    }

    async fn delete(&self, token: &str, key: &str) -> Answer {
        self.send(self.http.delete(self.object(key)).bearer_auth(token)).await
    }

    async fn list(&self, token: &str) -> Answer {
        self.send(
            self.http
                .get(self.url(&format!("/storage/v1/list/{BUCKET}")))
                .bearer_auth(token),
        )
        .await
    }

    async fn admin(&self, method: Method, path: &str, body: Value) {
        let response = self
            .http
            .request(method, self.url(path))
            .bearer_auth(ADMIN)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{path}: {}", response.text().await.unwrap());
    }

    /// Every file under the local backend's root, relative to it.
    fn stored_files(&self) -> Vec<String> {
        fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    out.push(path.strip_prefix(root).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(self.dir.path(), self.dir.path(), &mut out);
        out.sort();
        out
    }
}

/// A server with runtime tenancy and the storage API, `TENANT_A` and `TENANT_B`
/// registered and active.
async fn rig() -> Option<Rig> {
    // The admin token keeps its state through a control role, so the engine runs as a
    // role of its own, which owns the database and seeds it.
    let db = common::control::separated_database("storage_object_tenant").await?;
    let url = db.engine_url();
    let admin = PostgresAdapter::new(&url).await.unwrap();
    seed(&admin).await;
    let (schema, schema_json) = compiled().await;
    let dir = tempfile::tempdir().unwrap();
    let storage = storage(dir.path());
    let issuer = TestIssuer::start().await;
    let config = ServerConfig {
        cors_enabled: false,
        auth: Some(common::test_issuer::oidc_config(&issuer, false)),
        admin_api_enabled: true,
        admin_token: Some(ADMIN.to_string()),
        storage_token: Some(STORAGE_ADMIN.to_string()),
        storage,
        cache_enabled: false,
        ..ServerConfig::default()
    };
    let mut config = common::control::on(&db, config);
    config.tenancy.runtime.enabled = true;
    // Its requests are sent to 127.0.0.1, which the default tenant answers on.
    config.tenancy.runtime.default_hosts = vec!["127.0.0.1".to_string()];
    let server = Box::pin(fraiseql_server::build_server(config, schema.into()))
        .await
        .expect("the server builds with runtime tenancy and storage");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let rig = Rig {
        base: format!("http://127.0.0.1:{port}"),
        http: reqwest::Client::new(),
        issuer,
        dir,
        _stop: stop,
        _db: db,
    };
    for key in [TENANT_A, TENANT_B] {
        rig.admin(
            Method::PUT,
            &format!("/api/v1/admin/tenants/{key}"),
            json!({ "schema": schema_json, "connection": { "connection_string": url } }),
        )
        .await;
    }
    Some(rig)
}

fn ok(answer: &Answer, what: &str) {
    assert!(answer.0 < 300, "{what}: {answer:?}");
}

/// The same subject's token for another tenant reads, lists and describes nothing of the
/// first tenant's object, and the first tenant still reads it.
#[tokio::test]
async fn another_tenant_does_not_see_an_object() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let (a, b) = (rig.token(TENANT_A), rig.token(TENANT_B));
    ok(&rig.put(&a, "seen.txt", "body-of-a").await, "A stores");
    assert_eq!(rig.get(&a, "seen.txt").await, (200, "body-of-a".to_string()));

    let read = rig.get(&b, "seen.txt").await;
    assert_eq!(read.0, 404, "B reads A's object: {read:?}");
    assert!(!read.1.contains("body-of-a"));
    let listed = rig.list(&b).await;
    assert_eq!(listed.0, 200, "{listed:?}");
    assert!(!listed.1.contains("seen.txt"), "B lists A's object: {listed:?}");
    let described = rig
        .send(
            rig.http
                .get(rig.url(&format!("/storage/v1/metadata/{BUCKET}/seen.txt")))
                .bearer_auth(&b),
        )
        .await;
    assert_eq!(described.0, 404, "B reads A's object's metadata: {described:?}");
    let described = rig
        .send(
            rig.http
                .put(rig.url(&format!("/storage/v1/metadata/{BUCKET}/seen.txt")))
                .bearer_auth(&b)
                .json(&json!({ "metadata": { "k": "v" } })),
        )
        .await;
    assert!(described.0 >= 400, "B sets A's object's metadata: {described:?}");

    assert_eq!(rig.get(&a, "seen.txt").await, (200, "body-of-a".to_string()), "A after B");
    assert!(rig.list(&a).await.1.contains("seen.txt"), "A lists its object");
}

/// Another tenant's write to the same key stores its own object: neither tenant's bytes
/// replace the other's, and each lives under its own backend key.
#[tokio::test]
async fn another_tenant_does_not_overwrite_an_object() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let (a, b) = (rig.token(TENANT_A), rig.token(TENANT_B));
    ok(&rig.put(&a, "shared.txt", "body-of-a").await, "A stores");
    ok(&rig.put(&b, "shared.txt", "body-of-b").await, "B stores its own");
    assert_eq!(rig.get(&a, "shared.txt").await, (200, "body-of-a".to_string()));
    assert_eq!(rig.get(&b, "shared.txt").await, (200, "body-of-b".to_string()));

    let files = rig.stored_files();
    let holding = |body: &str| {
        files
            .iter()
            .filter(|f| std::fs::read_to_string(rig.dir.path().join(f)).unwrap_or_default() == body)
            .cloned()
            .collect::<Vec<_>>()
    };
    let (of_a, of_b) = (holding("body-of-a"), holding("body-of-b"));
    assert_eq!((of_a.len(), of_b.len()), (1, 1), "one stored copy each: {files:?}");
    assert_ne!(of_a, of_b, "the two tenants' bytes share a backend key: {files:?}");
    assert!(of_a[0].contains(TENANT_A) && of_b[0].contains(TENANT_B), "{files:?}");
}

/// Another tenant's delete of the same key removes nothing of the first tenant's.
#[tokio::test]
async fn another_tenant_does_not_delete_an_object() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let (a, b) = (rig.token(TENANT_A), rig.token(TENANT_B));
    ok(&rig.put(&a, "kept.txt", "body-of-a").await, "A stores");
    let deleted = rig.delete(&b, "kept.txt").await;
    assert_eq!(deleted.0, 404, "B deletes A's object: {deleted:?}");
    assert_eq!(rig.get(&a, "kept.txt").await, (200, "body-of-a".to_string()));
    assert!(
        rig.stored_files().iter().any(|f| f.ends_with("kept.txt")),
        "the bytes are gone: {:?}",
        rig.stored_files()
    );
}

/// A resumable upload session belongs to its tenant: the same subject's token for another
/// tenant neither reads its offset, nor appends to it, nor ends it.
#[tokio::test]
async fn another_tenant_does_not_reach_an_upload_session() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let (a, b) = (rig.token(TENANT_A), rig.token(TENANT_B));
    let created = rig
        .http
        .post(rig.url(&format!("/storage/v1/uploads/{BUCKET}/resumed.txt")))
        .bearer_auth(&a)
        .header("Tus-Resumable", "1.0.0")
        .header("Upload-Length", "6")
        .header("content-type", "text/plain")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status().as_u16(), 201, "{:?}", created.text().await);
    let session = created.headers()["location"].to_str().unwrap().to_string();
    let session = if session.starts_with("http") {
        session
    } else {
        rig.url(&session)
    };

    let head =
        |token: &str| rig.http.head(&session).bearer_auth(token).header("Tus-Resumable", "1.0.0");
    assert_eq!(rig.send(head(&a)).await.0, 200, "A reads its own session");
    assert_eq!(rig.send(head(&b)).await.0, 404, "B reads A's session");
    let appended = rig
        .send(
            rig.http
                .patch(&session)
                .bearer_auth(&b)
                .header("Tus-Resumable", "1.0.0")
                .header("Upload-Offset", "0")
                .header("content-type", "application/offset+octet-stream")
                .body("BBBBBB"),
        )
        .await;
    assert_eq!(appended.0, 404, "B appends to A's session: {appended:?}");
    let ended = rig
        .send(rig.http.delete(&session).bearer_auth(&b).header("Tus-Resumable", "1.0.0"))
        .await;
    assert_eq!(ended.0, 404, "B ends A's session: {ended:?}");

    let finished = rig
        .send(
            rig.http
                .patch(&session)
                .bearer_auth(&a)
                .header("Tus-Resumable", "1.0.0")
                .header("Upload-Offset", "0")
                .header("content-type", "application/offset+octet-stream")
                .body("AAAAAA"),
        )
        .await;
    assert!(finished.0 < 300, "A completes its session: {finished:?}");
    assert_eq!(rig.get(&a, "resumed.txt").await, (200, "AAAAAA".to_string()));
    assert_eq!(rig.get(&b, "resumed.txt").await.0, 404, "B reads A's completed upload");
}

/// A resumable upload in one tenant does not hold the key against another tenant: each
/// may have its own session for the same key at once.
#[tokio::test]
async fn an_upload_session_holds_the_key_in_its_own_tenant_only() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    for tenant in [TENANT_A, TENANT_B] {
        let created = rig
            .send(
                rig.http
                    .post(rig.url(&format!("/storage/v1/uploads/{BUCKET}/both.txt")))
                    .bearer_auth(rig.token(tenant))
                    .header("Tus-Resumable", "1.0.0")
                    .header("Upload-Length", "4")
                    .header("content-type", "text/plain"),
            )
            .await;
        assert_eq!(created.0, 201, "{tenant} opens its own session: {created:?}");
    }
}

/// A presigned read of a key another tenant stored is refused as absent, not signed.
#[tokio::test]
async fn another_tenant_is_not_signed_a_read() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let (a, b) = (rig.token(TENANT_A), rig.token(TENANT_B));
    ok(&rig.put(&a, "signed.txt", "body-of-a").await, "A stores");
    let presign = |token: &str| {
        rig.http
            .post(rig.url(&format!("/storage/v1/presign/{BUCKET}/signed.txt")))
            .bearer_auth(token)
            .json(&json!({ "operation": "download" }))
    };
    let own = rig.send(presign(&a)).await;
    let other = rig.send(presign(&b)).await;
    assert_eq!(other.0, 404, "B is signed A's object (A answered {own:?}): {other:?}");
}

/// Within one tenant nothing changes: the owner reads, lists and deletes its object, and
/// another subject of the same tenant reads it as absent.
#[tokio::test]
async fn within_a_tenant_ownership_is_unchanged() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    let owner = rig.token(TENANT_A);
    let neighbour = rig.token_of("u-pot-neighbour", TENANT_A);
    ok(&rig.put(&owner, "mine.txt", "body-of-owner").await, "the owner stores");
    assert_eq!(rig.get(&owner, "mine.txt").await, (200, "body-of-owner".to_string()));
    assert!(rig.list(&owner).await.1.contains("mine.txt"));
    assert_eq!(rig.get(&neighbour, "mine.txt").await.0, 404);
    ok(&rig.put(&owner, "mine.txt", "second").await, "the owner overwrites");
    assert_eq!(rig.get(&owner, "mine.txt").await, (200, "second".to_string()));
    ok(&rig.delete(&owner, "mine.txt").await, "the owner deletes");
    assert_eq!(rig.get(&owner, "mine.txt").await.0, 404);
}

/// The storage admin addresses the tenant a request names, and the default tenant when it
/// names none: a tenant's object is not the default tenant's.
#[tokio::test]
async fn the_storage_admin_addresses_the_named_tenant() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    ok(&rig.put(&rig.token(TENANT_A), "admin.txt", "body-of-a").await, "A stores");
    let as_admin = |tenant: Option<&str>| {
        let request = rig.http.get(rig.object("admin.txt")).bearer_auth(STORAGE_ADMIN);
        rig.send(match tenant {
            Some(tenant) => request.header("X-Tenant-ID", tenant),
            None => request,
        })
    };
    assert_eq!(as_admin(Some(TENANT_A)).await, (200, "body-of-a".to_string()));
    assert_eq!(as_admin(Some(TENANT_B)).await.0, 404, "in B");
    assert_eq!(as_admin(None).await.0, 404, "in the default tenant");
}

/// The storage admin reaches the default tenant only on one of its hosts, as any request
/// that names no tenant: on another host it is answered 421, and nothing is read.
#[tokio::test]
async fn the_storage_admin_reaches_the_default_tenant_only_on_its_hosts() {
    let Some(rig) = Box::pin(rig()).await else {
        return;
    };
    ok(
        &rig.put(STORAGE_ADMIN, "default.txt", "body-of-default").await,
        "the admin stores",
    );
    let on = |host: &str| {
        rig.send(
            rig.http
                .get(rig.object("default.txt"))
                .bearer_auth(STORAGE_ADMIN)
                .header("host", host),
        )
    };
    assert_eq!(on("127.0.0.1").await, (200, "body-of-default".to_string()), "a default host");
    let (status, body) = on("gone.example.test").await;
    assert_eq!(status, 421, "an unmapped host: {body}");
    assert!(
        body.contains("does not serve the requested host") && !body.contains("body-of-default"),
        "{body}"
    );
}

/// The suite's document compiles with no database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    let (schema, _) = compiled().await;
    assert!(schema.find_type("Item").is_some());
}
