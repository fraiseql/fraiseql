//! What `PUT` and `GET /storage/v1/object/{bucket}/{*key}` answer, byte for byte.
//!
//! Each cell drives one branch of the upload or download door and compares everything
//! the response carries: its status, every header, its body and the
//! [`AnotherTenants`](crate::AnotherTenants) marker, so a change beneath the doors that
//! changes any answer fails here.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
#![allow(missing_docs)] // Reason: test functions are self-describing

use std::fmt::Write as _;

use axum::{
    Extension,
    body::Body,
    http::{Request, header},
    response::Response,
};
use tower::ServiceExt as _;

use super::{StorageState, StorageUser, storage_router};
use crate::{
    AnotherTenants, ObjectTenant, STORAGE_ADMIN_ROLE,
    config::{BucketAccess, BucketConfig},
    metadata::NewStorageObject,
};

/// A response as text: the status line, each header sorted by name, the marker, a blank
/// line and the body.
async fn wire(response: Response) -> String {
    let marker = response.extensions().get::<AnotherTenants>().cloned();
    let mut out = format!("{}\n", response.status());
    let mut headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (name.as_str().to_owned(), String::from_utf8_lossy(value.as_bytes()).into_owned())
        })
        .collect();
    headers.sort();
    for (name, value) in headers {
        writeln!(out, "{name}: {value}").unwrap();
    }
    if let Some(AnotherTenants { owner, step }) = marker {
        writeln!(out, "marker: {:?} at {step}", owner.key()).unwrap();
    }
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    write!(out, "\n{}", String::from_utf8_lossy(&body)).unwrap();
    out
}

fn as_user(
    state: &StorageState,
    tenant: &ObjectTenant,
    user_id: &str,
    roles: &[&str],
) -> axum::Router {
    let user = StorageUser {
        user_id: Some(user_id.to_owned()),
        roles:   roles.iter().map(|r| (*r).to_owned()).collect(),
        claims:  crate::policy::ClaimValues::new(),
    };
    storage_router(state.clone())
        .layer(Extension(tenant.clone()))
        .layer(Extension(user))
}

fn anonymous(state: &StorageState) -> axum::Router {
    storage_router(state.clone()).layer(Extension(ObjectTenant::default_tenant()))
}

fn put(uri_key: &str, content_type: &str, body: &[u8]) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(format!("/storage/v1/object/docs/{uri_key}"))
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body.to_vec()))
        .unwrap()
}

fn get(bucket: &str, uri_key: &str) -> Request<Body> {
    Request::builder()
        .uri(format!("/storage/v1/object/{bucket}/{uri_key}"))
        .body(Body::empty())
        .unwrap()
}

async fn send(app: axum::Router, request: Request<Body>) -> String {
    wire(app.oneshot(request).await.unwrap()).await
}

/// Bucket `docs` with `access`, at most 64 bytes, `text/plain` and `text/html` only, inline
/// when asked.
async fn docs(access: BucketAccess, serve_inline: bool) -> (StorageState, impl std::any::Any) {
    let (state, keep) = super::test_state("docs", access).await;
    let bucket = BucketConfig {
        name: "docs".to_owned(),
        max_object_bytes: Some(64),
        allowed_mime_types: Some(vec!["text/plain".to_owned(), "text/html".to_owned()]),
        access,
        serve_inline,
        ..BucketConfig::default()
    };
    // A wider bucket beside it sizes the route's body limit past `docs`'s own, so an
    // object too large for `docs` reaches the door's size check.
    let wide = BucketConfig {
        name: "wide".to_owned(),
        max_object_bytes: Some(1024),
        ..BucketConfig::default()
    };
    let state = state.with_buckets([("docs".to_owned(), bucket), ("wide".to_owned(), wide)].into());
    (state, keep)
}

/// Compare each cell with its golden answer. A failure prints every cell as the golden
/// table it would be.
fn check(door: &str, cells: &[(&str, String)], golden: &[(&str, &str)]) {
    let said: Vec<(&str, &str)> = cells.iter().map(|(name, said)| (*name, said.as_str())).collect();
    let table = said.iter().fold(String::new(), |mut table, (name, said)| {
        writeln!(table, "    ({name:?}, {said:?}),").unwrap();
        table
    });
    assert_eq!(said.len(), golden.len(), "{door}: one golden answer per cell; said:\n{table}");
    for ((name, said), (golden_name, golden)) in said.iter().zip(golden) {
        assert_eq!(name, golden_name, "{door}: cells in golden order");
        assert_eq!(said, golden, "{door} {name}; said:\n{table}");
    }
}

const DEFAULT: ObjectTenant = ObjectTenant::default_tenant();

async fn stored_by_a(state: &StorageState) {
    let said =
        send(as_user(state, &DEFAULT, "user-a", &["user"]), put("a.txt", "text/plain", b"A")).await;
    assert!(said.starts_with("200 OK"), "{said}");
}

#[tokio::test]
async fn put_answers_are_unchanged() {
    let (state, _keep) = docs(BucketAccess::Private, false).await;
    stored_by_a(&state).await;
    let a = || as_user(&state, &DEFAULT, "user-a", &["user"]);
    let b = || as_user(&state, &DEFAULT, "user-b", &["user"]);
    let admin = || as_user(&state, &DEFAULT, "root", &[STORAGE_ADMIN_ROLE]);
    let with_meta = |key: &str, value: &[u8]| {
        let mut request = put(key, "text/plain", b"M");
        request
            .headers_mut()
            .insert("x-fraiseql-meta-colour", header::HeaderValue::from_bytes(value).unwrap());
        request
    };
    let unknown_bucket = Request::builder()
        .method("PUT")
        .uri("/storage/v1/object/nope/x.txt")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from("x"))
        .unwrap();

    let cells = [
        ("unsafe key", send(a(), put("x%5Cy", "text/plain", b"x")).await),
        ("unknown bucket", send(a(), unknown_bucket).await),
        (
            "anonymous create",
            send(anonymous(&state), put("n.txt", "text/plain", b"x")).await,
        ),
        ("another's overwrite", send(b(), put("a.txt", "text/plain", b"B")).await),
        ("metadata not utf-8", send(a(), with_meta("m.txt", b"\xff")).await),
        ("metadata without grant", send(a(), with_meta("m.txt", b"red")).await),
        ("too large", send(a(), put("big.txt", "text/plain", &[b'x'; 65])).await),
        ("mime refused", send(a(), put("p.png", "image/png", b"x")).await),
        ("created", send(a(), put("c.txt", "text/plain", b"hello")).await),
        ("own overwrite", send(a(), put("a.txt", "text/plain", b"AA")).await),
        ("admin with metadata", send(admin(), with_meta("m.txt", b"red")).await),
    ];
    check("PUT", &cells, PUT_GOLDEN);
}

#[tokio::test]
async fn get_answers_are_unchanged() {
    let (state, _keep) = docs(BucketAccess::Private, true).await;
    stored_by_a(&state).await;
    let acme = ObjectTenant::new(Some("acme")).unwrap();
    let other = ObjectTenant::new(Some("other")).unwrap();
    let said =
        send(as_user(&state, &acme, "user-a", &["user"]), put("held.txt", "text/plain", b"H"))
            .await;
    assert!(said.starts_with("200 OK"), "{said}");
    let html = send(
        as_user(&state, &DEFAULT, "user-a", &["user"]),
        put("page.html", "text/html", b"<p>"),
    )
    .await;
    assert!(html.starts_with("200 OK"), "{html}");

    // An upload signed for but never read: its row is pending, its bytes are in the
    // backend only.
    let row = |key: &str, etag: Option<&str>| NewStorageObject {
        bucket:       "docs".to_owned(),
        key:          key.to_owned(),
        content_type: "text/plain".to_owned(),
        size_bytes:   0,
        etag:         etag.map(str::to_owned),
        owner_id:     Some("user-a".to_owned()),
    };
    state
        .metadata
        .reserve(&DEFAULT, &row("pending.txt", None), None)
        .await
        .unwrap()
        .unwrap();
    state.backend.upload("docs/pending.txt", b"late", "text/plain").await.unwrap();
    // A row whose etag a migration cleared.
    state.metadata.upsert(&DEFAULT, &row("cleared.txt", None)).await.unwrap();
    state.backend.upload("docs/cleared.txt", b"old", "text/plain").await.unwrap();
    // A row whose bytes are gone.
    state.metadata.upsert(&DEFAULT, &row("gone.txt", Some("\"e\""))).await.unwrap();

    let a = || as_user(&state, &DEFAULT, "user-a", &["user"]);
    let b = || as_user(&state, &DEFAULT, "user-b", &["user"]);
    let cells = [
        ("unsafe key", send(a(), get("docs", "x%5Cy")).await),
        ("unknown bucket", send(a(), get("nope", "a.txt")).await),
        ("missing, anonymous", send(anonymous(&state), get("docs", "never.txt")).await),
        ("missing", send(a(), get("docs", "never.txt")).await),
        (
            "held by another tenant",
            send(as_user(&state, &other, "user-b", &["user"]), get("docs", "held.txt")).await,
        ),
        ("another's, anonymous", send(anonymous(&state), get("docs", "a.txt")).await),
        ("another's", send(b(), get("docs", "a.txt")).await),
        ("own", send(a(), get("docs", "a.txt")).await),
        ("own html, inline bucket", send(a(), get("docs", "page.html")).await),
        ("pending, settled on read", send(a(), get("docs", "pending.txt")).await),
        ("cleared etag, settled on read", send(a(), get("docs", "cleared.txt")).await),
        ("bytes gone", send(a(), get("docs", "gone.txt")).await),
    ];
    check("GET", &cells, GET_GOLDEN);
}

#[tokio::test]
async fn a_public_read_bucket_answers_are_unchanged() {
    let (state, _keep) = docs(BucketAccess::PublicRead, false).await;
    stored_by_a(&state).await;
    let cells = [
        ("own, anonymous", send(anonymous(&state), get("docs", "a.txt")).await),
        ("missing, anonymous", send(anonymous(&state), get("docs", "never.txt")).await),
    ];
    check("GET", &cells, PUBLIC_GOLDEN);
}

const PUT_GOLDEN: &[(&str, &str)] = &[
    (
        "unsafe key",
        "400 Bad Request\ncontent-length: 132\ncontent-type: application/json\n\n{\"error\":{\"code\":\"invalid_key\",\"message\":\"Invalid storage key: Invalid storage key: '\\\\' is not allowed; use '/' as the separator\"}}",
    ),
    (
        "unknown bucket",
        "404 Not Found\ncontent-length: 66\ncontent-type: application/json\n\n{\"error\":{\"code\":\"bucket_not_found\",\"message\":\"Bucket not found\"}}",
    ),
    (
        "anonymous create",
        "401 Unauthorized\ncontent-length: 69\ncontent-type: application/json\n\n{\"error\":{\"code\":\"unauthorized\",\"message\":\"Authentication required\"}}",
    ),
    (
        "another's overwrite",
        "403 Forbidden\ncontent-length: 56\ncontent-type: application/json\n\n{\"error\":{\"code\":\"forbidden\",\"message\":\"Access denied\"}}",
    ),
    (
        "metadata not utf-8",
        "400 Bad Request\ncontent-length: 107\ncontent-type: application/json\n\n{\"error\":{\"code\":\"invalid_metadata\",\"message\":\"metadata header x-fraiseql-meta-colour is not valid UTF-8\"}}",
    ),
    (
        "metadata without grant",
        "403 Forbidden\ncontent-length: 131\ncontent-type: application/json\n\n{\"error\":{\"code\":\"forbidden\",\"message\":\"Setting object metadata requires the set_metadata permission, which write does not imply\"}}",
    ),
    (
        "too large",
        "413 Payload Too Large\ncontent-length: 78\ncontent-type: application/json\n\n{\"error\":{\"code\":\"payload_too_large\",\"message\":\"Object exceeds maximum size\"}}",
    ),
    (
        "mime refused",
        "415 Unsupported Media Type\ncontent-length: 92\ncontent-type: application/json\n\n{\"error\":{\"code\":\"mime_type_rejected\",\"message\":\"Content type not allowed for this bucket\"}}",
    ),
    (
        "created",
        "200 OK\ncontent-length: 0\netag: \"2cf24dba5fb0a30e26e83b2ac5b9e29e\"\n\n",
    ),
    (
        "own overwrite",
        "200 OK\ncontent-length: 0\netag: \"58bb119c35513a451d24dc20ef0e9031\"\n\n",
    ),
    (
        "admin with metadata",
        "200 OK\ncontent-length: 0\netag: \"08f271887ce94707da822d5263bae19d\"\n\n",
    ),
];
const GET_GOLDEN: &[(&str, &str)] = &[
    (
        "unsafe key",
        "400 Bad Request\ncontent-length: 132\ncontent-type: application/json\n\n{\"error\":{\"code\":\"invalid_key\",\"message\":\"Invalid storage key: Invalid storage key: '\\\\' is not allowed; use '/' as the separator\"}}",
    ),
    (
        "unknown bucket",
        "404 Not Found\ncontent-length: 66\ncontent-type: application/json\n\n{\"error\":{\"code\":\"bucket_not_found\",\"message\":\"Bucket not found\"}}",
    ),
    (
        "missing, anonymous",
        "401 Unauthorized\ncontent-length: 69\ncontent-type: application/json\n\n{\"error\":{\"code\":\"unauthorized\",\"message\":\"Authentication required\"}}",
    ),
    (
        "missing",
        "404 Not Found\ncontent-length: 59\ncontent-type: application/json\n\n{\"error\":{\"code\":\"not_found\",\"message\":\"Object not found\"}}",
    ),
    (
        "held by another tenant",
        "404 Not Found\ncontent-length: 59\ncontent-type: application/json\nmarker: Some(\"acme\") at read\n\n{\"error\":{\"code\":\"not_found\",\"message\":\"Object not found\"}}",
    ),
    (
        "another's, anonymous",
        "401 Unauthorized\ncontent-length: 69\ncontent-type: application/json\n\n{\"error\":{\"code\":\"unauthorized\",\"message\":\"Authentication required\"}}",
    ),
    (
        "another's",
        "404 Not Found\ncontent-length: 59\ncontent-type: application/json\n\n{\"error\":{\"code\":\"not_found\",\"message\":\"Object not found\"}}",
    ),
    (
        "own",
        "200 OK\ncache-control: private, no-store\ncontent-disposition: inline\ncontent-length: 1\ncontent-type: text/plain\netag: \"559aead08264d5795d3909718cdd05ab\"\nx-content-type-options: nosniff\n\nA",
    ),
    (
        "own html, inline bucket",
        "200 OK\ncache-control: private, no-store\ncontent-disposition: attachment\ncontent-length: 3\ncontent-type: text/html\netag: \"33f2799467177287a29260780a107ac9\"\nx-content-type-options: nosniff\n\n<p>",
    ),
    (
        "pending, settled on read",
        "200 OK\ncache-control: private, no-store\ncontent-disposition: inline\ncontent-length: 4\ncontent-type: text/plain\netag: \"089001a35679a33ef3db0ca350db9b9a\"\nx-content-type-options: nosniff\n\nlate",
    ),
    (
        "cleared etag, settled on read",
        "200 OK\ncache-control: private, no-store\ncontent-disposition: inline\ncontent-length: 3\ncontent-type: text/plain\netag: \"cba06b5736faf67e54b07b561eae9439\"\nx-content-type-options: nosniff\n\nold",
    ),
    (
        "bytes gone",
        "404 Not Found\ncontent-length: 72\ncontent-type: application/json\n\n{\"error\":{\"code\":\"not_found\",\"message\":\"File not found: docs/gone.txt\"}}",
    ),
];
const PUBLIC_GOLDEN: &[(&str, &str)] = &[
    (
        "own, anonymous",
        "200 OK\ncache-control: public, max-age=3600\ncontent-disposition: attachment\ncontent-length: 1\ncontent-type: text/plain\netag: \"559aead08264d5795d3909718cdd05ab\"\nx-content-type-options: nosniff\n\nA",
    ),
    (
        "missing, anonymous",
        "404 Not Found\ncontent-length: 59\ncontent-type: application/json\n\n{\"error\":{\"code\":\"not_found\",\"message\":\"Object not found\"}}",
    ),
];
