//! Storage object-safety gate: the HTTP surface against a real S3 backend.
//!
//! Runs the `fraiseql-storage` router end to end over a MinIO service and a
//! PostgreSQL metadata table (both Dagger-bound in CI via `MINIO_ENDPOINT` /
//! `DATABASE_URL`; local spawns with the `local-testcontainers` feature), and
//! asserts the properties the storage subsystem is supposed to have:
//!
//! - a presigned upload creates an ownership record, is readable through the API afterwards, and
//!   cannot be taken over by another user (#866);
//! - object bytes with no metadata row are not served (#866);
//! - keys that alias onto one stored object are refused (#813);
//! - the upload/download/delete round-trip and the presigned-download fetch still work;
//! - a function answering a query mints a download link for the caller its own check admits, and
//!   the link serves the object, as an attachment, for as long as it was minted for (#1861; built
//!   with `functions-runtime-deno`).
//!
//! Before #813/#866 this file tested a *second* storage stack — a metadata-less
//! router under `fraiseql_server::storage` with no per-object ownership, which
//! carried its own copy of the key validator and of the Azure key encoder. That
//! stack is gone; there is one storage implementation and this is its gate.
//!
//! Skips cleanly when no MinIO endpoint or database is available.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test helpers
#![allow(missing_docs)] // Reason: test code
#![allow(clippy::items_after_statements)] // Reason: test helpers defined near use site
#![allow(clippy::doc_markdown)] // Reason: MinIO is a proper name, not a code item
#![allow(clippy::print_stderr)] // Reason: skip message when no MinIO endpoint is available
#![allow(clippy::future_not_send)] // Reason: AWS SDK / reqwest futures are not Send; tests run single-threaded
#![allow(clippy::large_futures)] // Reason: AWS SDK futures are inherently large; boxing would obscure test logic

#[cfg(feature = "aws-s3")]
mod minio_tests {
    use std::{collections::HashMap, sync::Arc};

    use aws_config::BehaviorVersion;
    use aws_sdk_s3::{Client, config::Credentials};
    use axum::{
        Extension, Router,
        body::Body,
        http::{Request, StatusCode, header},
    };
    use fraiseql_storage::{
        StorageMetadataRepo, StorageRlsEvaluator, StorageState, StorageUser,
        config::{BucketAccess, BucketConfig},
        storage_router,
    };
    use tower::ServiceExt;

    const BUCKET: &str = "fraiseql-test";
    const MINIO_USER: &str = "minioadmin";
    const MINIO_PASS: &str = "minioadmin";
    const REGION: &str = "us-east-1";

    /// The logical bucket name in the URL path. Distinct from the S3 bucket:
    /// the router prefixes it onto the backend key, so objects land at
    /// `s3://fraiseql-test/docs/<key>`.
    pub const LOGICAL_BUCKET: &str = "docs";

    /// Create the test bucket, tolerating "already exists" so the tests can share
    /// one Dagger-bound MinIO service (they run with --test-threads=1).
    async fn ensure_bucket(s3: &Client) {
        if let Err(e) = s3.create_bucket().bucket(BUCKET).send().await {
            let msg = format!("{e:?}").to_lowercase();
            assert!(
                msg.contains("alreadyexists") || msg.contains("alreadyowned"),
                "create test bucket failed: {e:?}"
            );
        }
    }

    /// Build an AWS SDK S3 client pointed at the given MinIO endpoint.
    async fn build_s3_client(endpoint: &str) -> Client {
        let creds = Credentials::new(MINIO_USER, MINIO_PASS, None, None, "test");
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(aws_config::Region::new(REGION))
            .endpoint_url(endpoint)
            .credentials_provider(creds)
            .load()
            .await;
        let s3_cfg = aws_sdk_s3::config::Builder::from(&config).force_path_style(true).build();
        Client::from_conf(s3_cfg)
    }

    /// The full storage runtime: MinIO backend + PostgreSQL metadata + RLS.
    ///
    /// Returns `None` (with a printed reason) when either service is absent, so
    /// the suite skips rather than fails outside the provisioned leg. The
    /// service guards are returned alongside and must be held for the test.
    pub async fn storage_state() -> Option<(StorageState, impl std::any::Any)> {
        let Some(minio) = fraiseql_test_support::minio().await else {
            eprintln!("SKIP: no MINIO_ENDPOINT");
            return None;
        };
        // MinIO is bound, so this IS the provisioned storage leg — a missing
        // database means the leg is misconfigured, not that the suite is being
        // run somewhere without services. Fail loudly rather than skip: a
        // self-skipping test reports exactly like a passing one.
        let pg = fraiseql_test_support::postgres().await.expect(
            "MINIO_ENDPOINT is set but DATABASE_URL is not: the storage gate needs both, and \
             silently skipping here would report the object-safety properties as verified",
        );

        let s3 = build_s3_client(minio.url()).await;
        ensure_bucket(&s3).await;

        let backend = temp_env::async_with_vars(
            [
                ("AWS_ACCESS_KEY_ID", Some(MINIO_USER)),
                ("AWS_SECRET_ACCESS_KEY", Some(MINIO_PASS)),
                ("AWS_DEFAULT_REGION", Some(REGION)),
            ],
            fraiseql_storage::create_backend(&fraiseql_storage::config::StorageConfig {
                backend:      "s3".to_string(),
                path:         None,
                bucket:       Some(BUCKET.to_string()),
                region:       Some(REGION.to_string()),
                endpoint:     Some(minio.url().to_string()),
                project_id:   None,
                account_name: None,
            }),
        )
        .await
        .expect("create_backend must build the S3 backend");

        let pool = sqlx::PgPool::connect(pg.url()).await.expect("connect to PostgreSQL");
        fraiseql_storage::migrations::run_storage_migration(&pool)
            .await
            .expect("ensure the object-metadata table");
        // The policy table lives in schema `fraiseql_control`, created by its store.
        fraiseql_storage::StoragePolicyStore::new(pool.clone())
            .provision()
            .await
            .unwrap();
        sqlx::query("TRUNCATE _fraiseql_storage_objects")
            .execute(&pool)
            .await
            .expect("truncate metadata");
        sqlx::query("TRUNCATE _fraiseql_storage_uploads")
            .execute(&pool)
            .await
            .expect("truncate upload sessions");

        let mut buckets = HashMap::new();
        buckets.insert(
            LOGICAL_BUCKET.to_string(),
            BucketConfig {
                name: LOGICAL_BUCKET.to_string(),
                max_object_bytes: Some(8 * 1024 * 1024),
                allowed_mime_types: None,
                access: BucketAccess::Private,
                transform_presets: None,
                serve_inline: false,
                policies: None,
                upload_ttl_secs: None,
                // The functions the download-link cells declare; no other test mints.
                link_functions: vec!["reportDownload".to_string(), "openLink".to_string()],
                ..BucketConfig::default()
            },
        );

        let state = StorageState::new(
            Arc::new(backend),
            Arc::new(StorageMetadataRepo::new(pool.clone())),
            StorageRlsEvaluator::new(),
            buckets,
            Arc::new(fraiseql_storage::UploadSessionRepo::new(pool.clone())),
            Arc::new(fraiseql_storage::StoragePolicyStore::new(pool)),
        );
        Some((state, (minio, pg, s3)))
    }

    fn router_for(state: StorageState, user_id: &str) -> Router {
        storage_router(state)
            .layer(axum::Extension(fraiseql_storage::ObjectTenant::default_tenant()))
            .layer(Extension(StorageUser {
                claims:  fraiseql_storage::ClaimValues::new(),
                user_id: Some(user_id.to_string()),
                roles:   vec!["user".to_string()],
            }))
    }

    fn get_req(key: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(format!("/storage/v1/object/{LOGICAL_BUCKET}/{key}"))
            .body(Body::empty())
            .unwrap()
    }

    fn put_req(key: &str, body: &[u8]) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(format!("/storage/v1/object/{LOGICAL_BUCKET}/{key}"))
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(body.to_vec()))
            .unwrap()
    }

    fn presign_upload_req(key: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/storage/v1/presign/{LOGICAL_BUCKET}/{key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"operation":"upload","content_type":"text/plain","expires_in_secs":300}"#,
            ))
            .unwrap()
    }

    async fn url_from_presign(app: Router, req: Request<Body>) -> String {
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "presign should succeed");
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        json["url"].as_str().expect("presign response carries a url").to_string()
    }

    // -----------------------------------------------------------------------
    // #866 — a presigned upload owns its object
    // -----------------------------------------------------------------------

    /// The whole point of #866: the client uploads straight to S3, and the
    /// object is still owned, still readable through the API, and still covered
    /// by the H9/B4 overwrite gate.
    #[tokio::test]
    async fn presigned_upload_is_owned_readable_and_not_stealable() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let key = "reports/q3.txt";
        let payload = b"PRESIGNED PAYLOAD";

        // A signs and uploads directly to S3, bypassing the server entirely.
        let url =
            url_from_presign(router_for(state.clone(), "user-a"), presign_upload_req(key)).await;
        let put = reqwest::Client::new()
            .put(&url)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(payload.to_vec())
            .send()
            .await
            .expect("direct PUT to the presigned URL");
        assert!(put.status().is_success(), "direct upload failed: {}", put.status());

        // Signing recorded ownership — the server never saw the bytes.
        let row = state
            .metadata
            .get(&fraiseql_storage::ObjectTenant::default_tenant(), LOGICAL_BUCKET, key)
            .await
            .unwrap()
            .expect("presigning must create the metadata row");
        assert_eq!(row.owner_id.as_deref(), Some("user-a"));
        assert!(row.pending, "the row is an unsettled claim until the object is first read");

        // …so B cannot take it over, through either door.
        assert_eq!(
            router_for(state.clone(), "user-b")
                .oneshot(presign_upload_req(key))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "B4: presign(upload) over another user's object must be refused"
        );
        assert_eq!(
            router_for(state.clone(), "user-b")
                .oneshot(put_req(key, b"PWNED"))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "H9: direct overwrite of another user's presign-uploaded object must be refused"
        );

        // …and A can read what A uploaded, which settles the claim.
        let resp = router_for(state.clone(), "user-a").oneshot(get_req(key)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "the object must be readable through the API");
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        assert_eq!(&body[..], payload);

        let row = state
            .metadata
            .get(&fraiseql_storage::ObjectTenant::default_tenant(), LOGICAL_BUCKET, key)
            .await
            .unwrap()
            .unwrap();
        assert!(!row.pending, "a read settles the claim");
        assert_eq!(row.size_bytes, i64::try_from(payload.len()).unwrap());
        assert!(row.etag.is_some());
    }

    /// Bytes in the object store that no metadata row describes are not an
    /// object: without an ownership record there is nothing for RLS to evaluate.
    #[tokio::test]
    async fn object_bytes_without_a_metadata_row_are_not_served() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let key = "orphan.txt";

        state
            .backend
            .upload(&format!("{LOGICAL_BUCKET}/{key}"), b"ORPHAN", "text/plain")
            .await
            .expect("plant the orphan directly in S3");

        assert_eq!(
            router_for(state.clone(), "user-a")
                .oneshot(get_req(key))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "an object with no ownership record must be unreachable"
        );
    }

    // -----------------------------------------------------------------------
    // #813 — aliasing keys are refused on a real backend too
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn aliasing_keys_are_refused_against_s3() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };

        assert_eq!(
            router_for(state.clone(), "user-a")
                .oneshot(put_req("secret.txt", b"ALICE"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        for alias in [
            "./secret.txt",
            "a/./secret.txt",
            "a//secret.txt",
            "%2e/secret.txt",
        ] {
            assert_eq!(
                router_for(state.clone(), "user-b")
                    .oneshot(put_req(alias, b"PWNED"))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST,
                "aliasing key {alias:?} must be refused"
            );
        }

        let row = state
            .metadata
            .get(&fraiseql_storage::ObjectTenant::default_tenant(), LOGICAL_BUCKET, "secret.txt")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_id.as_deref(), Some("user-a"), "ownership must be intact");
    }

    // -----------------------------------------------------------------------
    // Round-trip and presigned-download fetch (carried over from the legacy suite)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn upload_download_delete_roundtrip_through_the_api() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let key = "roundtrip/file.txt";
        let content = b"hello minio";

        assert_eq!(
            router_for(state.clone(), "user-a")
                .oneshot(put_req(key, content))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let resp = router_for(state.clone(), "user-a").oneshot(get_req(key)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        assert_eq!(&body[..], content);

        let delete = Request::builder()
            .method("DELETE")
            .uri(format!("/storage/v1/object/{LOGICAL_BUCKET}/{key}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router_for(state.clone(), "user-a").oneshot(delete).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );

        assert_eq!(
            router_for(state.clone(), "user-a")
                .oneshot(get_req(key))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "a deleted object must be gone from both the store and the metadata"
        );
        assert!(
            state
                .metadata
                .get(&fraiseql_storage::ObjectTenant::default_tenant(), LOGICAL_BUCKET, key)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Objects are scoped to their tenant, through the presign door too. A named tenant's
    /// signed upload targets that tenant's backend key and claims the key (with its
    /// metadata) in that tenant; another user of the tenant is refused as an overwrite,
    /// the owner can sign a read of it, and another tenant finds no object to sign.
    #[tokio::test]
    async fn presigning_is_scoped_to_the_requests_tenant() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let acme = fraiseql_storage::ObjectTenant::new(Some("acme")).unwrap();
        let in_acme = |user: &str, roles: &[&str]| {
            storage_router(state.clone())
                .layer(axum::Extension(acme.clone()))
                .layer(Extension(StorageUser {
                    claims:  fraiseql_storage::ClaimValues::new(),
                    user_id: Some(user.to_string()),
                    roles:   roles.iter().map(|r| (*r).to_string()).collect(),
                }))
        };
        let key = "tenant/signed.txt";
        let payload = b"SIGNED IN ACME";

        let mut sign = presign_upload_req(key);
        sign.headers_mut().insert("x-fraiseql-meta-k", "v".parse().unwrap());
        let url = url_from_presign(in_acme("user-a", &["fraiseql:storage:admin"]), sign).await;
        assert!(
            url.contains(&format!("/.fraiseql-tenants/acme/{LOGICAL_BUCKET}/{key}")),
            "the signed upload must target the tenant's backend key: {url}"
        );
        let put = reqwest::Client::new()
            .put(&url)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(payload.to_vec())
            .send()
            .await
            .expect("direct PUT to the presigned URL");
        assert!(put.status().is_success(), "direct upload failed: {}", put.status());

        let row = state
            .metadata
            .get(&acme, LOGICAL_BUCKET, key)
            .await
            .unwrap()
            .expect("presigning must claim the key in the tenant");
        assert_eq!(row.owner_id.as_deref(), Some("user-a"));
        assert_eq!(row.metadata.get("k").map(String::as_str), Some("v"));

        assert_eq!(
            in_acme("user-b", &["user"])
                .oneshot(presign_upload_req(key))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "another user of the tenant signed an overwrite"
        );

        let download = || {
            Request::builder()
                .method("POST")
                .uri(format!("/storage/v1/presign/{LOGICAL_BUCKET}/{key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"operation":"download","expires_in_secs":300}"#))
                .unwrap()
        };
        let url = url_from_presign(in_acme("user-a", &["user"]), download()).await;
        let fetched = reqwest::get(&url).await.expect("fetch the presigned URL");
        assert_eq!(fetched.status(), 200);
        assert_eq!(fetched.bytes().await.unwrap().as_ref(), payload);

        assert_eq!(
            router_for(state.clone(), "user-a").oneshot(download()).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "the default tenant signed a read of a named tenant's object"
        );
    }

    /// A presigned *download* URL must actually fetch the bytes from S3.
    #[tokio::test]
    async fn presigned_download_url_serves_the_object() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let key = "signed/read.txt";
        let payload = b"signed download";

        assert_eq!(
            router_for(state.clone(), "user-a")
                .oneshot(put_req(key, payload))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let req = Request::builder()
            .method("POST")
            .uri(format!("/storage/v1/presign/{LOGICAL_BUCKET}/{key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"operation":"download","expires_in_secs":300}"#))
            .unwrap();
        let url = url_from_presign(router_for(state.clone(), "user-a"), req).await;

        let fetched = reqwest::get(&url).await.expect("fetch the presigned URL");
        assert_eq!(fetched.status(), 200);
        assert_eq!(fetched.bytes().await.unwrap().as_ref(), payload);
    }

    /// #369: a resumable upload assembles through REAL S3 multipart — chunks
    /// become parts, completion assembles the object and settles the shared
    /// metadata row, and the ordinary download route serves the bytes. The S3
    /// 5 MiB minimum part size is enforced up front as a clean 400, and a
    /// foreign session stays invisible through the S3 path too.
    #[tokio::test]
    async fn resumable_upload_assembles_through_s3_multipart() {
        let Some((state, _keep)) = storage_state().await else {
            return;
        };
        let app = router_for(state.clone(), "user-a");

        let declared: usize = 6 * 1024 * 1024;
        let create = Request::builder()
            .method("POST")
            .uri(format!("/storage/v1/uploads/{LOGICAL_BUCKET}/big.bin"))
            .header("Upload-Length", declared.to_string())
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(create).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let location = resp.headers().get(header::LOCATION).unwrap().to_str().unwrap().to_string();

        let patch = |offset: usize, chunk: Vec<u8>| {
            Request::builder()
                .method("PATCH")
                .uri(&location)
                .header(header::CONTENT_TYPE, "application/offset+octet-stream")
                .header("Upload-Offset", offset.to_string())
                .body(Body::from(chunk))
                .unwrap()
        };

        // An undersized non-final chunk is refused before any backend call:
        // S3 would reject the sub-5-MiB part only at completion time.
        let resp = app.clone().oneshot(patch(0, vec![0xAB; 1024 * 1024])).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "a 1 MiB non-final chunk must be refused up front (S3 minimum part size)"
        );

        // 5 MiB part, then the 1 MiB tail (final part may be undersized).
        let part1 = 5 * 1024 * 1024;
        let resp = app.clone().oneshot(patch(0, vec![0xAB; part1])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(resp.headers().get("Upload-Offset").unwrap(), &part1.to_string());

        let resp = app.clone().oneshot(patch(part1, vec![0xCD; declared - part1])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(resp.headers().get("Upload-Offset").unwrap(), &declared.to_string());

        // The shared metadata row settled with the real size.
        let row = state
            .metadata
            .get(&fraiseql_storage::ObjectTenant::default_tenant(), LOGICAL_BUCKET, "big.bin")
            .await
            .unwrap()
            .expect("metadata row exists");
        assert!(!row.pending, "completion must confirm the metadata row");
        assert_eq!(row.size_bytes, i64::try_from(declared).unwrap());

        // The assembled object is served by the ordinary download route.
        let resp = app.clone().oneshot(get_req("big.bin")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.len(), declared, "the assembled object has the declared size");
        assert_eq!(body[0], 0xAB, "part 1 leads");
        assert_eq!(body[declared - 1], 0xCD, "the tail part closes");

        // A foreign session is invisible through the S3 path as well.
        let create = Request::builder()
            .method("POST")
            .uri(format!("/storage/v1/uploads/{LOGICAL_BUCKET}/foreign.bin"))
            .header("Upload-Length", declared.to_string())
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(create).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let foreign = resp.headers().get(header::LOCATION).unwrap().to_str().unwrap().to_string();
        let other = router_for(state.clone(), "user-b");
        let resp = other
            .oneshot(Request::builder().method("HEAD").uri(&foreign).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}

/// #1861: a function answering a query hands its caller a download link.
///
/// The whole path a client takes, short of HTTP: a GraphQL field backed by a Deno function
/// that checks its caller, the request:query host, the storage service minting on MinIO,
/// and the link fetched as a client would fetch it.
#[cfg(all(feature = "aws-s3", feature = "functions-runtime-deno"))]
mod download_links {
    use std::{collections::HashMap, sync::Arc};

    use fraiseql_core::{
        runtime::{Executor, RuntimeConfig},
        schema::{
            ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, QueryDefinition,
            TypeDefinition,
        },
        security::SecurityContext,
    };
    use fraiseql_functions::{
        FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
        runtime::deno::{DenoConfig, DenoRuntime},
    };
    use fraiseql_server::{
        function_storage::FunctionStorageService,
        query_bridge::ExecutorSource,
        routes::{graphql::AppState, query_function::FunctionQueryResolver},
        subsystems::BeforeMutationHooks,
    };
    use fraiseql_storage::{ObjectTenant, PutObject, StorageState, StorageUser};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    const KEY: &str = "team-x/march.pdf";
    const REPORT: &[u8] = b"%PDF march figures";

    /// Mints a link to its team's report for an admin whose scopes name the team, and
    /// answers null to anyone else: the function's own check.
    const REPORT_DOWNLOAD: &str = r"
export default async (event) => {
    const auth = JSON.parse(Deno.core.ops.fraiseql_auth_context());
    const team = event.team;
    if (!auth.roles.includes('admin') || !auth.scopes.includes('team:' + team)) {
        return null;
    }
    const url = await Deno.core.ops.fraiseql_storage_download_url(
        'docs', team + '/march.pdf', 120, { filename: 'march.pdf' });
    return { url };
};
";

    /// Mints for anyone, with the lifetime and tenant it is asked for: the store's own
    /// confinement is all that stands between it and a link.
    const OPEN_LINK: &str = r"
export default async (event) => {
    const options = event.tenant ? { tenant: event.tenant } : undefined;
    const url = await Deno.core.ops.fraiseql_storage_download_url(
        'docs', 'team-x/march.pdf', event.secs, options);
    return { url };
};
";

    fn schema() -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.types.push(TypeDefinition {
            fields: vec![FieldDefinition::new("url", FieldType::String)],
            ..TypeDefinition::new("Link", "")
        });
        let mut report = QueryDefinition::new("reportLink", "Link").with_function("reportDownload");
        report.nullable = true;
        report.arguments.push(ArgumentDefinition::new("team", FieldType::String));
        let mut open = QueryDefinition::new("openLink", "Link").with_function("openLink");
        open.nullable = true;
        open.arguments.push(ArgumentDefinition::new("secs", FieldType::Int));
        open.arguments.push(ArgumentDefinition::optional("tenant", FieldType::String));
        let mut rogue = QueryDefinition::new("rogueLink", "Link").with_function("rogueLink");
        rogue.nullable = true;
        rogue.arguments.push(ArgumentDefinition::new("secs", FieldType::Int));
        schema.queries.extend([report, open, rogue]);
        schema.build_indexes();
        schema
    }

    /// The executor answering the three fields, and what must outlive it: the storage
    /// service holds the executor source weakly.
    fn executor(state: &StorageState) -> (Arc<Executor>, impl std::any::Any) {
        let mut observer = FunctionObserver::new();
        observer
            .register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default()).unwrap());
        let modules: HashMap<String, FunctionModule> = [
            ("reportDownload", REPORT_DOWNLOAD),
            ("openLink", OPEN_LINK),
            ("rogueLink", OPEN_LINK),
        ]
        .into_iter()
        .map(|(name, source)| {
            let module = FunctionModule::from_source(
                name.to_string(),
                source.to_string(),
                RuntimeType::Deno,
            );
            (name.to_string(), module)
        })
        .collect();
        let service = Arc::new(FunctionStorageService::new(state.clone()));
        let hooks = BeforeMutationHooks::new(TriggerRegistry::new(), modules, Arc::new(observer))
            .with_storage(Arc::clone(&service));
        let resolver = FunctionQueryResolver::new(Arc::new(hooks));
        let executor = Arc::new(Executor::with_config(
            schema(),
            Arc::new(FailingAdapter::new()),
            RuntimeConfig::default().with_query_function_resolver(Arc::new(resolver)),
        ));
        let app = AppState::new(Arc::clone(&executor));
        let source = ExecutorSource::of(&app);
        service.bind_tenants(&source);
        (executor, (app, source))
    }

    /// An admin of `tenant` whose scopes name `team`.
    fn admin(name: &str, tenant: &str, team: &str) -> SecurityContext {
        SecurityContext::service_account(
            name,
            "req-1861",
            vec!["admin".to_string()],
            vec![format!("team:{team}")],
            Some(tenant.into()),
        )
    }

    /// The nightly job's report, stored in `acme` as the job: the admins who download it
    /// are neither its owner nor storage admins.
    async fn store_the_report(state: &StorageState) {
        let job = StorageUser {
            user_id: Some("system_job:nightly".to_string()),
            roles:   Vec::new(),
            claims:  fraiseql_storage::ClaimValues::new(),
        };
        let put = PutObject {
            bucket:       super::minio_tests::LOGICAL_BUCKET,
            key:          KEY,
            body:         REPORT,
            content_type: "application/pdf",
            metadata:     None,
        };
        state
            .put_object(&ObjectTenant::new(Some("acme")).unwrap(), &job, put)
            .await
            .expect("the job stores its report");
    }

    /// The `url` a field answered, or `None` when it answered null.
    fn url(answer: &serde_json::Value, field: &str) -> Option<String> {
        answer["data"][field]["url"].as_str().map(str::to_owned)
    }

    #[tokio::test]
    async fn a_scoped_admin_downloads_their_teams_report_which_the_read_rule_would_refuse() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        store_the_report(&state).await;
        let (executor, _keep_source) = executor(&state);
        let ada = admin("ada", "acme", "team-x");

        // The bucket's read rule refuses her: she neither owns the report nor administers
        // storage. The link is the function's decision, not that rule's.
        let reader = StorageUser {
            user_id: Some("service_account:ada".to_string()),
            roles:   vec!["admin".to_string()],
            claims:  fraiseql_storage::ClaimValues::new(),
        };
        let direct = state
            .get_object(&ObjectTenant::new(Some("acme")).unwrap(), &reader, "docs", KEY)
            .await;
        assert!(direct.is_err(), "the read rule let her read it directly");

        let answer = executor
            .execute_with_security(
                r#"{ reportLink(team: "team-x") { url } }"#,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(ada.clone()),
            )
            .await
            .unwrap();
        let link = url(&answer, "reportLink");
        assert!(link.is_some(), "no link: {answer}");
        let link = link.unwrap();
        let fetched = reqwest::get(&link).await.unwrap();

        assert_eq!(fetched.status(), 200, "{link}");
        assert_eq!(fetched.headers()["content-disposition"], "attachment; filename=\"march.pdf\"");
        assert_eq!(fetched.bytes().await.unwrap().as_ref(), REPORT);
    }

    #[tokio::test]
    async fn an_admin_scoped_to_another_team_gets_null() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        store_the_report(&state).await;
        let (executor, _keep_source) = executor(&state);

        let answer = executor
            .execute_with_security(
                r#"{ reportLink(team: "team-x") { url } }"#,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(
                    (admin("ada", "acme", "team-y")).clone(),
                ),
            )
            .await
            .unwrap();

        assert_eq!(answer["data"]["reportLink"], serde_json::Value::Null, "{answer}");
    }

    /// Another tenant's admin, even scoped to the same team, gets a link into their own
    /// tenant, where the report is not.
    #[tokio::test]
    async fn another_tenants_admin_gets_a_link_to_nothing() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        store_the_report(&state).await;
        let (executor, _keep_source) = executor(&state);

        let answer = executor
            .execute_with_security(
                r#"{ reportLink(team: "team-x") { url } }"#,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(
                    (admin("gil", "globex", "team-x")).clone(),
                ),
            )
            .await
            .unwrap();
        let link = url(&answer, "reportLink");
        assert!(link.is_some(), "no link: {answer}");
        let link = link.unwrap();

        assert_eq!(reqwest::get(&link).await.unwrap().status(), 404, "{link}");
    }

    #[tokio::test]
    async fn an_anonymous_caller_gets_no_link() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        let (executor, _keep_source) = executor(&state);

        let refused = executor.execute("{ openLink(secs: 60) { url } }", None).await;

        let message = format!("{refused:?}");
        assert!(refused.is_err(), "{message}");
        assert!(message.contains("storage_download_url"), "{message}");
    }

    #[tokio::test]
    async fn a_function_the_bucket_does_not_name_gets_no_link() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        let (executor, _keep_source) = executor(&state);

        let refused = executor
            .execute_with_security(
                "{ rogueLink(secs: 60) { url } }",
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(
                    (admin("ada", "acme", "team-x")).clone(),
                ),
            )
            .await;

        let message = format!("{refused:?}");
        assert!(message.contains("link_functions"), "{message}");
    }

    #[tokio::test]
    async fn a_caller_pinned_to_a_tenant_cannot_name_one() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        let (executor, _keep_source) = executor(&state);

        let refused = executor
            .execute_with_security(
                r#"{ openLink(secs: 60, tenant: "globex") { url } }"#,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(
                    (admin("ada", "acme", "team-x")).clone(),
                ),
            )
            .await;

        let message = format!("{refused:?}");
        assert!(message.contains("cannot name a tenant"), "{message}");
    }

    /// A link lives at most the bucket's cap, and no longer than it was minted for.
    #[tokio::test]
    async fn a_link_lives_no_longer_than_minted_for_and_the_cap() {
        let Some((state, _keep)) = super::minio_tests::storage_state().await else {
            return;
        };
        store_the_report(&state).await;
        let (executor, _keep_source) = executor(&state);
        let ada = admin("ada", "acme", "team-x");

        let past_the_cap = executor
            .execute_with_security(
                "{ openLink(secs: 301) { url } }",
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(ada.clone()),
            )
            .await;
        let answer = executor
            .execute_with_security(
                "{ openLink(secs: 1) { url } }",
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(ada.clone()),
            )
            .await
            .unwrap();
        let link = url(&answer, "openLink");
        assert!(link.is_some(), "no link: {answer}");
        let link = link.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let expired = reqwest::get(&link).await.unwrap().status();

        let message = format!("{past_the_cap:?}");
        assert!(message.contains("1 to 300 seconds"), "{message}");
        assert_eq!(expired, 403, "{link}");
    }
}
