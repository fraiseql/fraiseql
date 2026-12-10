//! Storing and fetching one object, under the storage rules, for any caller.
//!
//! [`StorageState::put_object`] and [`StorageState::get_object`] are the upload and the
//! download with every rule the storage API applies to them: the key's safety, the
//! bucket's write and read rules, the owner-or-admin rule on an overwrite, the
//! `set_metadata` grant, the bucket's size and MIME limits, and the tenant every object is
//! scoped to. The HTTP doors are thin wrappers over them, and so is every other caller,
//! which therefore cannot store or fetch an object under looser rules than HTTP does.
//!
//! A refusal is a [`StorageRefusal`]: each caller words it for its own transport.

use fraiseql_error::FraiseQLError;
use fraiseql_time::Timestamp;

use crate::{
    config::BucketAccess,
    metadata::NewStorageObject,
    policy::MetadataValues,
    routes::{StorageState, StorageUser},
    tenant::ObjectTenant,
};

/// One upload, as [`StorageState::put_object`] takes it.
#[derive(Debug)]
pub struct PutObject<'a> {
    /// The bucket to store into.
    pub bucket:       &'a str,
    /// The object's key in that bucket.
    pub key:          &'a str,
    /// The object's bytes.
    pub body:         &'a [u8],
    /// The object's content type.
    pub content_type: &'a str,
    /// The user-defined metadata supplied with the upload: `None` when none was, else the
    /// map, or why it could not be read.
    ///
    /// Supplying metadata needs the `set_metadata` grant, which `write` does not imply;
    /// an upload that supplies none keeps whatever the object already carried.
    pub metadata:     Option<Result<MetadataValues, String>>,
}

/// An object [`StorageState::get_object`] fetched, with what its bucket says about
/// serving it.
#[derive(Debug, Clone)]
pub struct FetchedObject {
    /// The object's bytes.
    pub data:         Vec<u8>,
    /// The object's content type, as stored.
    pub content_type: String,
    /// The object's entity tag.
    pub etag:         Option<String>,
    /// Who may read the bucket it was fetched from.
    pub access:       BucketAccess,
    /// Whether that bucket serves safe content types inline.
    pub serve_inline: bool,
}

/// Why [`StorageState::put_object`] or [`StorageState::get_object`] did not do what it
/// was asked.
#[derive(Debug)]
#[non_exhaustive]
pub enum StorageRefusal {
    /// The key is unsafe or aliasing; the error says how.
    InvalidKey(FraiseQLError),
    /// No bucket of that name is configured.
    BucketNotFound,
    /// The caller has no identity, and the bucket's rules need one.
    Unauthenticated,
    /// The caller may not write that object.
    Forbidden,
    /// The supplied metadata could not be read; the message says why.
    InvalidMetadata(String),
    /// The caller supplied metadata without the `set_metadata` grant.
    MetadataNotGranted,
    /// The object is larger than the bucket allows.
    TooLarge {
        /// The object's size, in bytes.
        size:      usize,
        /// The bucket's limit, in bytes.
        max_bytes: u64,
    },
    /// The bucket does not accept the object's content type.
    MimeTypeRejected,
    /// The object is missing, or the caller may not read it: the two are one answer, so
    /// neither tells the caller which it was.
    NotFound {
        /// Another tenant holding the key, for the server to record; never for the
        /// caller.
        held_by: Option<ObjectTenant>,
    },
    /// The metadata store or the backend failed.
    Backend(FraiseQLError),
    /// The bucket does not name the function asking for a download link.
    LinkNotGranted,
    /// The link's requested lifetime is zero or longer than the bucket allows.
    LinkExpiry {
        /// The lifetime asked for, in seconds.
        requested: u64,
        /// The longest the bucket allows, in seconds.
        max_secs:  u64,
    },
    /// The download filename cannot be carried in a `Content-Disposition` header; the
    /// message says why.
    InvalidFilename(String),
}

impl StorageState {
    /// Store `put` in `tenant`, as `user`, under the storage rules.
    ///
    /// In order: the key's safety, the bucket, the write rule (a create needs a `write`
    /// grant for the key, an overwrite the owner or an admin), the `set_metadata` grant
    /// when metadata is supplied, the bucket's size limit and its content types. Nothing
    /// reaches the backend before all of them pass.
    ///
    /// Returns the stored object's entity tag.
    ///
    /// # Errors
    ///
    /// The [`StorageRefusal`] naming the first rule that refused, or the failure.
    pub async fn put_object(
        &self,
        tenant: &ObjectTenant,
        user: &StorageUser,
        put: PutObject<'_>,
    ) -> Result<String, StorageRefusal> {
        let PutObject {
            bucket: bucket_name,
            key,
            body,
            content_type,
            metadata,
        } = put;
        check_key(key)?;

        // Snapshot the bucket map for the whole request: a policy pushed over the
        // admin API mid-request must not decide half of it (#974).
        let buckets = self.buckets.load();
        let bucket = buckets.get(bucket_name).ok_or(StorageRefusal::BucketNotFound)?;

        // Load any existing object so an overwrite is gated on ownership, not just on the
        // bucket-level write permission (H9 overwrite IDOR). Done before any backend work.
        let existing = self
            .metadata
            .get(tenant, bucket_name, key)
            .await
            .map_err(StorageRefusal::Backend)?;

        // RLS: create requires authentication; overwrite requires owner or admin.
        if !self.rls.can_write_object(
            &user.caller(Timestamp::now()),
            bucket,
            key,
            existing.as_ref(),
        ) {
            tracing::warn!(
                bucket = %bucket_name,
                key = %key,
                user_id = ?user.user_id,
                overwrite = existing.is_some(),
                "Storage upload denied"
            );
            // Anonymous callers are always unauthenticated (no existence oracle); an
            // authenticated non-owner attempting an overwrite is forbidden.
            return Err(if user.user_id.is_none() {
                StorageRefusal::Unauthenticated
            } else {
                StorageRefusal::Forbidden
            });
        }

        // #1099: metadata supplied on the upload needs its own grant. Decided here,
        // beside the write gate and before any backend work, so a refusal costs no
        // upload and leaves no object.
        let supplied_metadata = match metadata {
            None => None,
            Some(parsed) => {
                let metadata = parsed.map_err(StorageRefusal::InvalidMetadata)?;
                if !self.rls.can_set_metadata(
                    &user.caller(Timestamp::now()),
                    bucket,
                    key,
                    existing.as_ref(),
                ) {
                    tracing::warn!(
                        bucket = %bucket.name,
                        key = %key,
                        user_id = ?user.user_id,
                        "Upload metadata denied: no set_metadata grant"
                    );
                    return Err(if user.user_id.is_none() {
                        StorageRefusal::Unauthenticated
                    } else {
                        StorageRefusal::MetadataNotGranted
                    });
                }
                Some(metadata)
            },
        };

        if let Some(max_bytes) = bucket.max_object_bytes {
            if body.len() as u64 > max_bytes {
                tracing::warn!(
                    bucket = %bucket_name,
                    key = %key,
                    size = body.len(),
                    max_bytes = max_bytes,
                    "Storage upload rejected: payload too large"
                );
                return Err(StorageRefusal::TooLarge {
                    size: body.len(),
                    max_bytes,
                });
            }
        }

        // Validate MIME type against the bucket's single policy (#876).
        if !bucket.allows_mime(content_type) {
            tracing::warn!(
                bucket = %bucket_name,
                key = %key,
                content_type = %content_type,
                "Storage upload rejected: MIME type not allowed"
            );
            return Err(StorageRefusal::MimeTypeRejected);
        }

        // Upload to backend. #336: scope the backend key by bucket so two buckets
        // cannot collide on the same object key.
        let object_key = tenant.backend_key(bucket_name, key);
        self.backend
            .upload(&object_key, body, content_type)
            .await
            .map_err(StorageRefusal::Backend)?;
        // The etag names the content, whatever the backend: the same hash a read computes
        // for an object that reached the backend without passing through here.
        let etag = object_etag(body);

        let new_obj = NewStorageObject {
            bucket: bucket_name.to_owned(),
            key: key.to_owned(),
            content_type: content_type.to_owned(),
            // Reason: body length is bounded by max_object_bytes config (set elsewhere); i64
            // capacity is 9.2 EB so wrap is unreachable.
            #[allow(clippy::cast_possible_wrap)]
            size_bytes: body.len() as i64,
            etag: Some(etag.clone()),
            owner_id: user.user_id.clone(),
        };
        self.metadata.upsert(tenant, &new_obj).await.map_err(StorageRefusal::Backend)?;
        // Applied after the row exists, and only when supplied: an upload that
        // sends no metadata leaves whatever the object already carried, rather than
        // silently clearing it on every overwrite.
        if let Some(metadata) = supplied_metadata {
            self.metadata
                .set_metadata(tenant, bucket_name, key, &metadata)
                .await
                .map_err(StorageRefusal::Backend)?;
        }
        Ok(etag)
    }

    /// Fetch `key` from `bucket` in `tenant`, as `user`, under the storage rules.
    ///
    /// A missing object and one `user` may not read are the same refusal (#876): an
    /// anonymous caller of a bucket that is not publicly readable is
    /// [`Unauthenticated`](StorageRefusal::Unauthenticated) either way, anyone else
    /// [`NotFound`](StorageRefusal::NotFound). A miss looks the key up in the other
    /// tenants every time, whatever the refusal, so how long it takes does not tell
    /// whether another tenant holds the key.
    ///
    /// An object a presigned upload wrote, or whose etag a migration cleared, has its
    /// metadata settled from the bytes fetched.
    ///
    /// # Errors
    ///
    /// The [`StorageRefusal`] naming the rule that refused, or the failure.
    pub async fn get_object(
        &self,
        tenant: &ObjectTenant,
        user: &StorageUser,
        bucket_name: &str,
        key: &str,
    ) -> Result<FetchedObject, StorageRefusal> {
        check_key(key)?;

        // Snapshot the bucket map for the whole request: a policy pushed over the
        // admin API mid-request must not decide half of it (#974).
        let buckets = self.buckets.load();
        let bucket = buckets.get(bucket_name).ok_or(StorageRefusal::BucketNotFound)?;
        let not_visible = |held_by: Option<ObjectTenant>| {
            if !bucket.allows_anonymous_read() && user.user_id.is_none() {
                StorageRefusal::Unauthenticated
            } else {
                StorageRefusal::NotFound { held_by }
            }
        };

        let row = match self.metadata.get(tenant, bucket_name, key).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                // A failed lookup records nothing: the object is already answered as
                // absent.
                let owner = self.metadata.held_elsewhere(tenant, bucket_name, key).await;
                return Err(not_visible(owner.ok().flatten()));
            },
            Err(e) => return Err(StorageRefusal::Backend(e)),
        };

        if !self.rls.can_read(&user.caller(Timestamp::now()), bucket, &row) {
            tracing::warn!(
                bucket = %bucket_name,
                key = %key,
                user_id = ?user.user_id,
                "Storage download denied: access forbidden"
            );
            return Err(not_visible(None));
        }

        // Download from backend (#336: bucket-scoped key).
        let data = self
            .backend
            .download(&tenant.backend_key(bucket_name, key))
            .await
            .map_err(StorageRefusal::Backend)?;
        // #866: a presigned upload wrote these bytes straight to the backend, so the
        // reservation made at signing time carries placeholder size/etag. This is the
        // first point at which the server has the object, so settle the row here rather
        // than serve metadata that contradicts the body.
        let etag = if row.pending {
            let etag = object_etag(&data);
            // Reason: `data.len()` is bounded by the bucket's max_object_bytes and by
            // the route body limit; i64 capacity is 9.2 EB, so the cast cannot wrap.
            #[allow(clippy::cast_possible_wrap)]
            let size = data.len() as i64;
            self.metadata
                .confirm(row.pk_storage_object, size, Some(&etag))
                .await
                .map_err(StorageRefusal::Backend)?;
            Some(etag)
        } else if let Some(etag) = row.etag {
            Some(etag)
        } else {
            // The migration clears a stored etag that was the object's key; this
            // read has the bytes, so it records their hash.
            let etag = object_etag(&data);
            self.metadata
                .settle_etag(row.pk_storage_object, &etag)
                .await
                .map_err(StorageRefusal::Backend)?;
            Some(etag)
        };
        Ok(FetchedObject {
            data,
            content_type: row.content_type,
            etag,
            access: bucket.access,
            serve_inline: bucket.serve_inline,
        })
    }
}

/// Refuse a key that is unsafe or aliasing, before any metadata or backend work.
///
/// #813: the backends validate the *composed* `"{bucket}/{key}"` deep inside their I/O
/// methods, which leaves the metadata lookups — keyed on the raw string — reachable with
/// a key the backend would later refuse. Validating the raw key first means the metadata
/// key and the backend key are the same canonical string on every path, and an unusable
/// key costs one refusal instead of a partially-applied request.
pub(crate) fn check_key(key: &str) -> Result<(), StorageRefusal> {
    crate::backend::validate_key(key).map_err(|e| {
        tracing::warn!(key = %key, error = %e, "Storage request rejected: unsafe object key");
        StorageRefusal::InvalidKey(e)
    })
}

/// The etag of an object: a hash of its content, quoted as an entity-tag.
///
/// A PUT computes it from the bytes it stores (#2130). A presign-uploaded object's
/// bytes never passed through the server, so its first read computes it from the
/// object it served, which is the thing the etag has to identify.
pub(crate) fn object_etag(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    // The first 16 bytes of the digest: plenty for an entity tag, and short
    // enough to read. `get` rather than a slice so the crate-wide
    // `indexing_slicing` deny holds; SHA-256 is always 32 bytes, so the
    // fallback is unreachable.
    let truncated = digest.get(..16).unwrap_or(&digest);
    format!("\"{}\"", hex::encode(truncated))
}
