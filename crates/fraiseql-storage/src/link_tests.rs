//! What a download link is refused for, and what a signed one says.
//!
//! The refusals run against the local backend, which signs nothing: a link every rule
//! admits reaches the backend and is refused there as unsupported. The signed links run
//! against an S3 backend that signs with fixed credentials and is never reached.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are the failure mechanism

use std::{collections::HashMap, sync::Arc};

use fraiseql_error::{FileError, FraiseQLError};

use super::{DEFAULT_LINK_MAX_SECS, DownloadLink, LINK_MAX_SECS_CEILING};
use crate::{
    BucketConfig, StorageMetadataRepo, StorageRlsEvaluator, StorageState, backend::StorageBackend,
    policy::StoragePolicyStore, service::StorageRefusal, tenant::ObjectTenant,
    uploads::UploadSessionRepo,
};

/// `reports`, which `reportLink` may link to, and `vault`, which names no function.
fn buckets(link_max_secs: Option<u64>) -> HashMap<String, BucketConfig> {
    HashMap::from([
        (
            "reports".to_owned(),
            BucketConfig {
                name: "reports".to_owned(),
                link_functions: vec!["reportLink".to_owned()],
                link_max_secs,
                ..BucketConfig::default()
            },
        ),
        (
            "vault".to_owned(),
            BucketConfig {
                name: "vault".to_owned(),
                ..BucketConfig::default()
            },
        ),
    ])
}

/// A state over `backend` that reads no metadata: a link reads nothing.
fn state(backend: StorageBackend, link_max_secs: Option<u64>) -> StorageState {
    let pool = || sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/unused").unwrap();
    StorageState::new(
        Arc::new(backend),
        Arc::new(StorageMetadataRepo::new(pool())),
        StorageRlsEvaluator::new(),
        buckets(link_max_secs),
        Arc::new(UploadSessionRepo::new(pool())),
        Arc::new(StoragePolicyStore::new(pool())),
    )
}

fn local(link_max_secs: Option<u64>) -> StorageState {
    state(StorageBackend::Local(crate::LocalBackend::new("/nonexistent")), link_max_secs)
}

fn link<'a>(bucket: &'a str, function: &'a str, expires_in_secs: u64) -> DownloadLink<'a> {
    DownloadLink {
        bucket,
        key: "team-x/march.pdf",
        function,
        expires_in_secs,
        filename: None,
    }
}

/// Whether `result` passed every rule and was refused by a backend that signs nothing.
fn reached_the_backend<T: std::fmt::Debug>(result: &Result<T, StorageRefusal>) -> bool {
    matches!(
        result,
        Err(StorageRefusal::Backend(FraiseQLError::File(FileError::Unsupported { .. })))
    )
}

#[tokio::test]
async fn a_function_the_bucket_does_not_name_is_refused() {
    let state = local(None);
    let tenant = ObjectTenant::default();

    let unnamed = state.download_url(&tenant, link("reports", "otherFunction", 60)).await;
    let none_named = state.download_url(&tenant, link("vault", "reportLink", 60)).await;
    let named = state.download_url(&tenant, link("reports", "reportLink", 60)).await;

    assert!(matches!(unnamed, Err(StorageRefusal::LinkNotGranted)), "{unnamed:?}");
    assert!(matches!(none_named, Err(StorageRefusal::LinkNotGranted)), "{none_named:?}");
    assert!(reached_the_backend(&named), "{named:?}");
}

#[tokio::test]
async fn a_link_lives_at_most_the_default_cap_when_the_bucket_sets_none() {
    let state = local(None);
    let tenant = ObjectTenant::default();

    let at_cap = state.download_url(&tenant, link("reports", "reportLink", 300)).await;
    let past = state.download_url(&tenant, link("reports", "reportLink", 301)).await;
    let zero = state.download_url(&tenant, link("reports", "reportLink", 0)).await;

    assert_eq!(DEFAULT_LINK_MAX_SECS, 300);
    assert!(reached_the_backend(&at_cap), "{at_cap:?}");
    assert!(
        matches!(
            past,
            Err(StorageRefusal::LinkExpiry {
                requested: 301,
                max_secs:  300,
            })
        ),
        "{past:?}"
    );
    assert!(matches!(zero, Err(StorageRefusal::LinkExpiry { requested: 0, .. })), "{zero:?}");
}

#[tokio::test]
async fn a_link_lives_at_most_the_buckets_cap() {
    let state = local(Some(LINK_MAX_SECS_CEILING));
    let tenant = ObjectTenant::default();

    let at_cap = state.download_url(&tenant, link("reports", "reportLink", 3600)).await;
    let past = state.download_url(&tenant, link("reports", "reportLink", 3601)).await;

    assert!(reached_the_backend(&at_cap), "{at_cap:?}");
    assert!(
        matches!(past, Err(StorageRefusal::LinkExpiry { max_secs: 3600, .. })),
        "{past:?}"
    );
}

#[tokio::test]
async fn a_filename_a_header_cannot_carry_is_refused() {
    let state = local(None);
    let tenant = ObjectTenant::default();

    for bad in [
        "",
        "a\"b.pdf",
        "a\\b.pdf",
        "a/b.pdf",
        "a;b.pdf",
        "r\u{e9}sum\u{e9}.pdf",
        "a\nb",
    ] {
        let named = DownloadLink {
            filename: Some(bad),
            ..link("reports", "reportLink", 60)
        };
        let refused = state.download_url(&tenant, named).await;
        assert!(
            matches!(refused, Err(StorageRefusal::InvalidFilename(_))),
            "{bad:?}: {refused:?}"
        );
    }
    let long = "a".repeat(256);
    let refused = state
        .download_url(
            &tenant,
            DownloadLink {
                filename: Some(&long),
                ..link("reports", "reportLink", 60)
            },
        )
        .await;
    assert!(matches!(refused, Err(StorageRefusal::InvalidFilename(_))), "{refused:?}");
}

#[tokio::test]
async fn an_unknown_bucket_and_an_unsafe_key_are_refused_before_anything_else() {
    let state = local(None);
    let tenant = ObjectTenant::default();

    let bucket = state.download_url(&tenant, link("nope", "reportLink", 60)).await;
    let key = state
        .download_url(
            &tenant,
            DownloadLink {
                key: "a/../b",
                ..link("reports", "otherFunction", 0)
            },
        )
        .await;

    assert!(matches!(bucket, Err(StorageRefusal::BucketNotFound)), "{bucket:?}");
    assert!(matches!(key, Err(StorageRefusal::InvalidKey(_))), "{key:?}");
}

/// A signed link names the tenant's object, lives as long as asked, and makes the store
/// answer with `attachment`, naming the filename when one is given.
#[cfg(feature = "aws-s3")]
#[tokio::test]
async fn a_signed_link_names_the_tenants_object_its_lifetime_and_an_attachment() {
    let backend = crate::backend::s3::S3Backend::signing_only("http://127.0.0.1:9", "physical");
    let state = state(StorageBackend::S3(backend), None);
    let acme = ObjectTenant::new(Some("acme")).unwrap();

    let named = state
        .download_url(
            &acme,
            DownloadLink {
                filename: Some("March report.pdf"),
                ..link("reports", "reportLink", 120)
            },
        )
        .await
        .unwrap();
    let bare = state
        .download_url(&ObjectTenant::default(), link("reports", "reportLink", 60))
        .await
        .unwrap();

    assert_eq!(named.method, "GET");
    assert!(
        named.url.contains("/physical/.fraiseql-tenants/acme/reports/team-x/march.pdf?"),
        "{}",
        named.url
    );
    assert!(named.url.contains("X-Amz-Expires=120"), "{}", named.url);
    assert!(
        named.url.contains(
            "response-content-disposition=attachment%3B%20filename%3D%22March%20report.pdf%22"
        ),
        "{}",
        named.url
    );
    assert!(bare.url.contains("/physical/reports/team-x/march.pdf?"), "{}", bare.url);
    assert!(bare.url.contains("X-Amz-Expires=60"), "{}", bare.url);
    assert!(bare.url.contains("response-content-disposition=attachment&"), "{}", bare.url);
}
