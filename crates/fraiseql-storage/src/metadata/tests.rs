#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test functions
#![allow(clippy::indexing_slicing)] // Reason: test fixtures index into known-shape collections; OOB indices correctly fail the test

use sqlx::PgPool;

use super::{NewStorageObject, StorageMetadataRepo, escape_like_prefix};

#[test]
fn escape_like_prefix_escapes_metacharacters() {
    // #339: %, _ and \ are escaped so the prefix matches literally.
    assert_eq!(escape_like_prefix("a%"), "a\\%");
    assert_eq!(escape_like_prefix("a_"), "a\\_");
    assert_eq!(escape_like_prefix("a\\"), "a\\\\");
    // Backslash is escaped first, so an existing escape sequence is preserved
    // rather than collapsed.
    assert_eq!(escape_like_prefix("a\\%"), "a\\\\\\%");
    // Ordinary prefixes are unchanged.
    assert_eq!(escape_like_prefix("docs/"), "docs/");
}

/// Connect to the harness Postgres (Dagger-bound in CI; a local spawn with the
/// `local-testcontainers` feature), create the schema, and truncate it so each test
/// starts from a clean table. The storage suite runs these with --test-threads=1, so
/// the shared bound database gives each test an isolated table without per-test DBs.
/// Returns the pool plus the service guard, which the caller holds for the test.
async fn setup_pg() -> (PgPool, fraiseql_test_support::Service) {
    let svc = fraiseql_test_support::postgres()
        .await
        .expect("DATABASE_URL must be set (or enable fraiseql-test-support/local-testcontainers)");
    let pool = sqlx::PgPool::connect(svc.url()).await.unwrap();
    // The SHIPPED DDL, not a copy of it. This suite used to carry its own
    // hand-written `CREATE TABLE`, so every assertion here was made against a
    // schema no deployment runs — a column added to the migration would not
    // have reddened a single metadata test.
    crate::migrations::run_storage_migration(&pool).await.unwrap();
    sqlx::query("TRUNCATE _fraiseql_storage_objects").execute(&pool).await.unwrap();
    (pool, svc)
}

fn sample_object(bucket: &str, key: &str) -> NewStorageObject {
    NewStorageObject {
        bucket:       bucket.to_string(),
        key:          key.to_string(),
        content_type: "image/png".to_string(),
        size_bytes:   1024,
        etag:         Some("abc123".to_string()),
        owner_id:     Some("user-1".to_string()),
    }
}

#[tokio::test]
async fn test_insert_metadata_returns_id() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    let id = repo
        .insert(&crate::ObjectTenant::default_tenant(), &sample_object("avatars", "photo.png"))
        .await
        .unwrap();
    assert!(id > 0, "insert should return a positive primary key");
}

#[tokio::test]
async fn test_get_metadata_by_bucket_and_key() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    let obj = sample_object("avatars", "photo.png");
    repo.insert(&crate::ObjectTenant::default_tenant(), &obj).await.unwrap();

    let row = repo
        .get(&crate::ObjectTenant::default_tenant(), "avatars", "photo.png")
        .await
        .unwrap();
    let row = row.expect("should find the inserted row");
    assert_eq!(row.bucket, "avatars");
    assert_eq!(row.key, "photo.png");
    assert_eq!(row.content_type, "image/png");
    assert_eq!(row.size_bytes, 1024);
    assert_eq!(row.etag.as_deref(), Some("abc123"));
    assert_eq!(row.owner_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn test_delete_metadata_removes_row() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    repo.insert(&crate::ObjectTenant::default_tenant(), &sample_object("avatars", "photo.png"))
        .await
        .unwrap();

    let deleted = repo
        .delete(&crate::ObjectTenant::default_tenant(), "avatars", "photo.png")
        .await
        .unwrap();
    assert!(deleted, "delete should return true for existing row");

    let row = repo
        .get(&crate::ObjectTenant::default_tenant(), "avatars", "photo.png")
        .await
        .unwrap();
    assert!(row.is_none(), "row should be gone after delete");

    let deleted_again = repo
        .delete(&crate::ObjectTenant::default_tenant(), "avatars", "photo.png")
        .await
        .unwrap();
    assert!(!deleted_again, "second delete should return false");
}

#[tokio::test]
async fn test_list_metadata_with_prefix() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    // Insert 5 objects: 2 match prefix "docs/", 3 don't
    for key in [
        "docs/readme.md",
        "docs/guide.pdf",
        "images/a.png",
        "images/b.png",
        "root.txt",
    ] {
        repo.insert(&crate::ObjectTenant::default_tenant(), &sample_object("bucket", key))
            .await
            .unwrap();
    }

    let rows = repo
        .list(&crate::ObjectTenant::default_tenant(), "bucket", Some("docs/"), 100, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "only docs/ prefix objects should match");
    assert!(rows.iter().all(|r| r.key.starts_with("docs/")));
}

#[tokio::test]
async fn test_list_prefix_treats_percent_literally() {
    // #339: the `prefix` argument is a literal key prefix, not a LIKE pattern.
    // A `%` in the prefix must match a literal percent sign, never act as a
    // wildcard. Unescaped, prefix "a%" becomes `LIKE 'a%%'` and matches every
    // key beginning with "a".
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    for key in ["a%b", "axb", "acb"] {
        repo.insert(&crate::ObjectTenant::default_tenant(), &sample_object("bucket", key))
            .await
            .unwrap();
    }

    let rows = repo
        .list(&crate::ObjectTenant::default_tenant(), "bucket", Some("a%"), 100, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "prefix 'a%' must match only the literal 'a%' prefix");
    assert_eq!(rows[0].key, "a%b");
}

#[tokio::test]
async fn test_list_prefix_treats_underscore_literally() {
    // #339: a `_` in the prefix must match a literal underscore, never the
    // LIKE single-character wildcard. Unescaped, prefix "a_" becomes
    // `LIKE 'a_%'` and matches every key whose second character is anything.
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    for key in ["a_b", "axb"] {
        repo.insert(&crate::ObjectTenant::default_tenant(), &sample_object("bucket", key))
            .await
            .unwrap();
    }

    let rows = repo
        .list(&crate::ObjectTenant::default_tenant(), "bucket", Some("a_"), 100, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "prefix 'a_' must match only the literal 'a_' prefix");
    assert_eq!(rows[0].key, "a_b");
}

#[tokio::test]
async fn test_list_prefix_treats_backslash_literally() {
    // #339: a `\` in the prefix must match a literal backslash. With an
    // `ESCAPE '\'` clause the prefix itself must be escaped so a trailing
    // backslash cannot escape the appended `%` wildcard.
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    for key in ["a\\b", "axb"] {
        repo.insert(&crate::ObjectTenant::default_tenant(), &sample_object("bucket", key))
            .await
            .unwrap();
    }

    let rows = repo
        .list(&crate::ObjectTenant::default_tenant(), "bucket", Some("a\\"), 100, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "prefix 'a\\' must match only the literal 'a\\' prefix");
    assert_eq!(rows[0].key, "a\\b");
}

#[tokio::test]
async fn test_list_metadata_pagination() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    // Insert 10 objects
    for i in 0..10 {
        repo.insert(
            &crate::ObjectTenant::default_tenant(),
            &sample_object("bucket", &format!("file-{i:02}.dat")),
        )
        .await
        .unwrap();
    }

    let page = repo
        .list(&crate::ObjectTenant::default_tenant(), "bucket", None, 3, 3)
        .await
        .unwrap();
    assert_eq!(page.len(), 3, "limit=3 should return 3 rows");
    // With key ordering, offset=3 should skip the first 3
    assert_eq!(page[0].key, "file-03.dat");
    assert_eq!(page[2].key, "file-05.dat");
}

#[tokio::test]
async fn test_upsert_metadata_on_reupload() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);

    let obj = sample_object("avatars", "photo.png");
    let id1 = repo.upsert(&crate::ObjectTenant::default_tenant(), &obj).await.unwrap();

    // Re-upload with different size and etag
    let updated = NewStorageObject {
        size_bytes: 2048,
        etag: Some("def456".to_string()),
        ..obj
    };
    let id2 = repo.upsert(&crate::ObjectTenant::default_tenant(), &updated).await.unwrap();

    assert_eq!(id1, id2, "upsert should return the same pk");

    let row = repo
        .get(&crate::ObjectTenant::default_tenant(), "avatars", "photo.png")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.size_bytes, 2048, "size should be updated");
    assert_eq!(row.etag.as_deref(), Some("def456"), "etag should be updated");
    assert!(row.updated_at >= row.created_at, "updated_at should be >= created_at");
}

/// Objects are scoped to their tenant: the same bucket and key in two tenants are two
/// rows, each found, listed, replaced, given metadata, reserved and removed only in its
/// own tenant.
#[tokio::test]
async fn each_tenant_sees_only_its_own_rows() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);
    let a = crate::ObjectTenant::new(Some("acme")).unwrap();
    let b = crate::ObjectTenant::new(Some("other")).unwrap();
    let default = crate::ObjectTenant::default_tenant();

    let pk_a = repo.insert(&a, &sample_object("docs", "x.txt")).await.unwrap();
    assert!(repo.get(&b, "docs", "x.txt").await.unwrap().is_none(), "B reads A's row");
    assert!(
        repo.get(&default, "docs", "x.txt").await.unwrap().is_none(),
        "default reads A's"
    );
    assert!(repo.list(&b, "docs", None, 10, 0).await.unwrap().is_empty(), "B lists A's row");
    assert!(repo.list(&b, "docs", Some("x"), 10, 0).await.unwrap().is_empty(), "by prefix");
    let tagged = crate::policy::MetadataValues::new();
    assert!(
        !repo.set_metadata(&b, "docs", "x.txt", &tagged).await.unwrap(),
        "B tags A's row"
    );
    assert!(
        repo.reserve(&b, &sample_object("docs", "x.txt"), Some(pk_a))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!repo.delete(&b, "docs", "x.txt").await.unwrap(), "B removes A's row");

    let mut own = sample_object("docs", "x.txt");
    own.owner_id = Some("user-b".to_string());
    let pk_b = repo.upsert(&b, &own).await.unwrap();
    assert_ne!(pk_a, pk_b, "B's upsert replaced A's row");
    let row_a = repo.get(&a, "docs", "x.txt").await.unwrap().unwrap();
    assert_eq!((row_a.pk_storage_object, row_a.owner_id.as_deref()), (pk_a, Some("user-1")));
    assert_eq!(repo.list(&a, "docs", None, 10, 0).await.unwrap().len(), 1);
    assert!(repo.delete(&a, "docs", "x.txt").await.unwrap());
    assert!(repo.get(&b, "docs", "x.txt").await.unwrap().is_some(), "A's delete removed B's");
}

/// The tenant holding a key another tenant asked for is named the same way on every run:
/// when the default tenant and a named tenant both hold it, the named tenant.
#[tokio::test]
async fn a_named_holder_is_preferred_over_the_default_tenant() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);
    let default = crate::ObjectTenant::default_tenant();
    let acme = crate::ObjectTenant::new(Some("acme")).unwrap();
    let other = crate::ObjectTenant::new(Some("other")).unwrap();
    repo.insert(&default, &sample_object("docs", "x.txt")).await.unwrap();
    repo.insert(&acme, &sample_object("docs", "x.txt")).await.unwrap();

    let held = repo.held_elsewhere(&other, "docs", "x.txt").await.unwrap();
    assert_eq!(held, Some(acme), "the named tenant is the holder named");
}

/// A key only the default tenant holds is held by the default tenant, not by no one.
#[tokio::test]
async fn a_key_only_the_default_tenant_holds_is_held_by_the_default_tenant() {
    let (pool, _container) = setup_pg().await;
    let repo = StorageMetadataRepo::new(pool);
    let default = crate::ObjectTenant::default_tenant();
    let other = crate::ObjectTenant::new(Some("other")).unwrap();
    repo.insert(&default, &sample_object("docs", "x.txt")).await.unwrap();

    let held = repo.held_elsewhere(&other, "docs", "x.txt").await.unwrap();
    assert_eq!(held, Some(default));
    assert_eq!(repo.held_elsewhere(&other, "docs", "y.txt").await.unwrap(), None, "unheld");
}
