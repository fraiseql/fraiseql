//! Object storage backends for file upload and download.
//!
//! Provides enum-based dispatch to local filesystem, AWS S3, Google Cloud Storage,
//! Azure Blob Storage, and S3-compatible European providers (Hetzner, Scaleway, OVH,
//! Exoscale, Backblaze B2, Cloudflare R2).

use std::time::Duration;

use fraiseql_error::{FileError, FraiseQLError, Result};
use fraiseql_time::Timestamp;
use serde::{Deserialize, Serialize};

pub mod local;
pub mod types;

/// Presigned URL for time-limited direct access to an object.
///
/// Can be used for direct uploads (PUT) or downloads (GET) without going through
/// the FraiseQL server, reducing server load and enabling client-side uploads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresignedUrl {
    /// The complete presigned URL (including query parameters)
    pub url:        String,
    /// When the URL expires (UTC)
    pub expires_at: Timestamp,
    /// HTTP method this URL is valid for (GET or PUT)
    pub method:     String,
}

impl PresignedUrl {
    /// Creates a new presigned URL.
    ///
    /// # Arguments
    ///
    /// * `url` - The complete presigned URL
    /// * `expires_at` - When the URL expires
    /// * `method` - HTTP method (GET or PUT)
    #[must_use]
    pub fn new(url: String, expires_at: Timestamp, method: &str) -> Self {
        Self {
            url,
            expires_at,
            method: method.to_uppercase(),
        }
    }
}

/// Capability trait for backends that support presigned URLs.
///
/// Not all backends support presigned URLs. For example, `LocalBackend` cannot
/// generate presigned URLs for direct client access (it's a filesystem, not a service).
///
/// This trait is implemented separately from `StorageBackend` to make it optional.
/// Check if a backend implements this trait before using presigned URL features.
#[cfg(feature = "aws-s3")]
#[allow(async_fn_in_trait)] // Reason: native async syntax avoids boxing overhead; Send bound enforced by implementors
pub trait PresignCapable {
    /// Generates a presigned URL for uploading an object (PUT).
    ///
    /// The returned URL can be used directly by clients to upload files without
    /// credentials, useful for browser-based uploads.
    ///
    /// # Arguments
    ///
    /// * `key` - The object key (storage path)
    /// * `content_type` - The MIME type for the upload
    /// * `expires_in` - How long the URL remains valid
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if URL generation fails.
    async fn presign_put(
        &self,
        key: &str,
        content_type: &str,
        expires_in: Duration,
    ) -> Result<PresignedUrl>;

    /// Generates a presigned URL for downloading an object (GET).
    ///
    /// The returned URL can be used directly by clients to download files,
    /// useful for serving content from S3 directly.
    ///
    /// # Arguments
    ///
    /// * `key` - The object key (storage path)
    /// * `expires_in` - How long the URL remains valid
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if URL generation fails.
    async fn presign_get(&self, key: &str, expires_in: Duration) -> Result<PresignedUrl>;
}

#[cfg(feature = "aws-s3")]
pub mod s3;

#[cfg(feature = "gcs")]
pub mod gcs;

#[cfg(feature = "azure-blob")]
pub mod azure;

#[cfg(test)]
#[path = "multi_region_access_point_tests.rs"]
mod multi_region_access_point_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod time_tests;

pub use local::LocalBackend;

#[cfg(feature = "azure-blob")]
pub use self::azure::AzureBackend;
#[cfg(feature = "gcs")]
pub use self::gcs::GcsBackend;
#[cfg(feature = "aws-s3")]
pub use self::s3::S3Backend;

/// Enum-based storage backend dispatch to local filesystem, S3, GCS, or Azure.
///
/// Provides unified async methods for file upload, download, deletion, existence checks,
/// and presigned URL generation across all supported providers.
///
/// # Errors
///
/// All methods return `FraiseQLError::File` on failure.
#[non_exhaustive]
pub enum StorageBackend {
    /// Local filesystem storage.
    Local(LocalBackend),
    /// AWS S3 storage.
    #[cfg(feature = "aws-s3")]
    S3(S3Backend),
    /// Hetzner Object Storage (S3-compatible).
    #[cfg(feature = "aws-s3")]
    Hetzner(S3Backend),
    /// Scaleway Object Storage (S3-compatible).
    #[cfg(feature = "aws-s3")]
    Scaleway(S3Backend),
    /// OVH Object Storage (S3-compatible).
    #[cfg(feature = "aws-s3")]
    Ovh(S3Backend),
    /// Exoscale Object Storage (S3-compatible).
    #[cfg(feature = "aws-s3")]
    Exoscale(S3Backend),
    /// Backblaze B2 (S3-compatible).
    #[cfg(feature = "aws-s3")]
    Backblaze(S3Backend),
    /// Cloudflare R2 (S3-compatible).
    #[cfg(feature = "aws-s3")]
    R2(S3Backend),
    /// Google Cloud Storage.
    #[cfg(feature = "gcs")]
    Gcs(GcsBackend),
    /// Azure Blob Storage.
    #[cfg(feature = "azure-blob")]
    Azure(AzureBackend),
}

impl StorageBackend {
    /// Uploads data and returns the storage key.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if the upload fails.
    pub async fn upload(&self, key: &str, data: &[u8], content_type: &str) -> Result<String> {
        match self {
            Self::Local(b) => b.upload(key, data, content_type).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.upload(key, data, content_type).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.upload(key, data, content_type).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.upload(key, data, content_type).await,
        }
    }

    /// Downloads the contents of the given key.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` with code `not_found` if the key does not exist,
    /// or other error codes on backend failures.
    pub async fn download(&self, key: &str) -> Result<Vec<u8>> {
        match self {
            Self::Local(b) => b.download(key).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.download(key).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.download(key).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.download(key).await,
        }
    }

    /// Deletes the object at the given key.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend failures.
    pub async fn delete(&self, key: &str) -> Result<()> {
        match self {
            Self::Local(b) => b.delete(key).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.delete(key).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.delete(key).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.delete(key).await,
        }
    }

    /// Checks whether an object exists at the given key.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend communication errors.
    pub async fn exists(&self, key: &str) -> Result<bool> {
        match self {
            Self::Local(b) => b.exists(key).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.exists(key).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.exists(key).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.exists(key).await,
        }
    }

    /// Generates a presigned (time-limited) URL for direct access to an object.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if presigned URLs are not supported by
    /// the backend or if generation fails.
    pub async fn presigned_url(&self, key: &str, expiry: Duration) -> Result<String> {
        match self {
            Self::Local(b) => b.presigned_url(key, expiry).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.presigned_url(key, expiry).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.presigned_url(key, expiry).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.presigned_url(key, expiry).await,
        }
    }

    /// Generates a presigned URL for uploading an object (PUT).
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if the backend does not support presigned
    /// URLs or if URL generation fails.
    #[cfg(feature = "aws-s3")]
    pub async fn presign_put(
        &self,
        key: &str,
        content_type: &str,
        expires_in: Duration,
    ) -> Result<PresignedUrl> {
        match self {
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.presign_put(key, content_type, expires_in).await,
            _ => Err(FraiseQLError::File(FileError::Unsupported {
                message: "presigned PUT not supported by this backend".to_string(),
            })),
        }
    }

    /// A presigned GET for downloading `key`, answered with `content_disposition` as its
    /// `Content-Disposition` when given.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if the backend does not presign, as only the
    /// S3-compatible ones do, or if signing fails.
    // Reason: without an S3-compatible backend compiled in, every backend refuses from
    // memory, but the signature is the one every caller awaits.
    #[allow(unknown_lints, clippy::unused_async_trait_impl)]
    pub async fn presign_download(
        &self,
        key: &str,
        expires_in: Duration,
        content_disposition: Option<&str>,
    ) -> Result<PresignedUrl> {
        match self {
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.presign_download(key, expires_in, content_disposition).await,
            _ => {
                let _ = (key, expires_in, content_disposition);
                Err(FraiseQLError::File(FileError::Unsupported {
                    message: "download links need an S3-compatible storage backend".to_string(),
                }))
            },
        }
    }

    /// Generates a presigned URL for downloading an object (GET).
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` if the backend does not support presigned
    /// URLs or if URL generation fails.
    #[cfg(feature = "aws-s3")]
    pub async fn presign_get(&self, key: &str, expires_in: Duration) -> Result<PresignedUrl> {
        match self {
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.presign_get(key, expires_in).await,
            _ => Err(FraiseQLError::File(FileError::Unsupported {
                message: "presigned GET not supported by this backend".to_string(),
            })),
        }
    }

    /// Lists objects in the bucket by prefix with pagination.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on I/O or backend failures.
    pub async fn list(
        &self,
        prefix: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<types::ListResult> {
        match self {
            Self::Local(b) => b.list(prefix, cursor, limit).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.list(prefix, cursor, limit).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.list(prefix, cursor, limit).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.list(prefix, cursor, limit).await,
        }
    }

    /// Smallest non-final chunk this backend accepts in a resumable upload.
    ///
    /// S3's multipart API refuses parts under `5 MiB` (except the last), and
    /// every S3-compatible provider FraiseQL supports enforces the same. GCS
    /// resumable sessions refuse a non-final chunk under `256 KiB`. The local
    /// backend appends to a staging file and Azure stages arbitrary blocks, so
    /// neither has a minimum. The route layer rejects an undersized non-final
    /// chunk up front, so the constraint is a clean `400` instead of a backend
    /// error at completion time.
    #[must_use]
    pub const fn multipart_min_chunk_bytes(&self) -> u64 {
        match self {
            Self::Local(_) => 1,
            #[cfg(feature = "aws-s3")]
            Self::S3(_)
            | Self::Hetzner(_)
            | Self::Scaleway(_)
            | Self::Ovh(_)
            | Self::Exoscale(_)
            | Self::Backblaze(_)
            | Self::R2(_) => 5 * 1024 * 1024,
            #[cfg(feature = "gcs")]
            Self::Gcs(_) => gcs::GCS_RESUMABLE_CHUNK_UNIT,
            #[cfg(feature = "azure-blob")]
            Self::Azure(_) => 1,
        }
    }

    /// Granularity this backend requires of a non-final resumable chunk.
    ///
    /// A minimum is not the whole constraint: GCS accepts a non-final chunk
    /// only when its length is an exact multiple of `256 KiB`, so a `300 KiB`
    /// chunk clears the minimum and is still refused — by GCS, mid-upload,
    /// with a message that reads like a client bug. The route layer applies
    /// this the same way it applies the minimum, up front. Every other backend
    /// returns `1`, which accepts any length.
    #[must_use]
    pub const fn multipart_chunk_multiple_bytes(&self) -> u64 {
        match self {
            Self::Local(_) => 1,
            #[cfg(feature = "aws-s3")]
            Self::S3(_)
            | Self::Hetzner(_)
            | Self::Scaleway(_)
            | Self::Ovh(_)
            | Self::Exoscale(_)
            | Self::Backblaze(_)
            | Self::R2(_) => 1,
            #[cfg(feature = "gcs")]
            Self::Gcs(_) => gcs::GCS_RESUMABLE_CHUNK_UNIT,
            #[cfg(feature = "azure-blob")]
            Self::Azure(_) => 1,
        }
    }

    /// Begin backend staging for a resumable upload (#369). Returns the opaque
    /// continuation state the session persists between chunks.
    ///
    /// `total_bytes` is the size the client declared (`Upload-Length`). GCS
    /// needs it before the first chunk, because a resumable session finalises
    /// the object when a chunk's `Content-Range` reaches the declared total;
    /// the other backends ignore it.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend failure.
    pub async fn multipart_begin(
        &self,
        key: &str,
        content_type: &str,
        total_bytes: u64,
    ) -> Result<serde_json::Value> {
        match self {
            Self::Local(b) => {
                let _ = (content_type, total_bytes); // used by other arms
                b.multipart_begin(key).await
            },
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => {
                let _ = total_bytes; // S3 parts carry their own numbering
                b.multipart_begin(key, content_type).await
            },
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.multipart_begin(key, content_type, total_bytes).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.multipart_begin(key, content_type, total_bytes).await,
        }
    }

    /// Append one chunk to a resumable upload's staging. Returns the updated
    /// continuation state.
    ///
    /// The caller (the route layer) serialises appends per session; this method
    /// assumes at most one in-flight append per upload.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend failure or an unsupported
    /// backend.
    pub async fn multipart_append(
        &self,
        key: &str,
        state: serde_json::Value,
        data: &[u8],
    ) -> Result<serde_json::Value> {
        match self {
            Self::Local(b) => b.multipart_append(key, state, data).await,
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.multipart_append(key, state, data).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.multipart_append(key, state, data).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.multipart_append(key, state, data).await,
        }
    }

    /// Finalise a resumable upload: the staged bytes become the object at
    /// `key`. Returns the object's etag.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend failure or an unsupported
    /// backend.
    pub async fn multipart_complete(&self, key: &str, state: &serde_json::Value) -> Result<String> {
        match self {
            Self::Local(b) => {
                let _ = state; // used by the S3 arm only
                b.multipart_complete(key).await
            },
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.multipart_complete(key, state).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.multipart_complete(key, state),
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.multipart_complete(key, state).await,
        }
    }

    /// Abort a resumable upload and discard its staged bytes.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::File` on backend failure or an unsupported
    /// backend.
    pub async fn multipart_abort(&self, key: &str, state: &serde_json::Value) -> Result<()> {
        match self {
            Self::Local(b) => {
                let _ = state; // used by the S3 arm only
                b.multipart_abort(key).await
            },
            #[cfg(feature = "aws-s3")]
            Self::S3(b)
            | Self::Hetzner(b)
            | Self::Scaleway(b)
            | Self::Ovh(b)
            | Self::Exoscale(b)
            | Self::Backblaze(b)
            | Self::R2(b) => b.multipart_abort(key, state).await,
            #[cfg(feature = "gcs")]
            Self::Gcs(b) => b.multipart_abort(key, state).await,
            #[cfg(feature = "azure-blob")]
            Self::Azure(b) => b.multipart_abort(key, state),
        }
    }
}

/// Build a `FileError::InvalidKey` rejection.
fn invalid_key(message: impl Into<String>) -> fraiseql_error::FraiseQLError {
    fraiseql_error::FraiseQLError::File(FileError::InvalidKey {
        message: message.into(),
    })
}

/// Decode the two hex digits following a `%` at `bytes[i]`, if they are present
/// and well-formed.
fn percent_escape_at(bytes: &[u8], i: usize) -> Option<u8> {
    let hi = bytes.get(i + 1)?;
    let lo = bytes.get(i + 2)?;
    let hi = char::from(*hi).to_digit(16)?;
    let lo = char::from(*lo).to_digit(16)?;
    // Both digits are < 16, so the combination fits in a u8.
    u8::try_from(hi * 16 + lo).ok()
}

/// Validates that a storage key is safe.
///
/// The guarantee this function exists to provide is **injectivity**: two keys
/// that differ as strings must never name the same stored object. Ownership,
/// the overwrite gate and the audit trail are all keyed on the metadata string
/// `(bucket, key)`, while the backing store resolves a path — so any pair of
/// spellings that collapse to one object silently defeats per-object ownership
/// (#813: `docs/./secret.txt`, `docs//secret.txt` and `docs/secret.txt` were
/// three metadata rows over one file).
///
/// Keys are **rejected, never canonicalised**. Rewriting `a/./b` to `a/b` would
/// make two keys the client believes are distinct into one object, which is the
/// same collision arriving through the front door.
///
/// A key must be a non-empty, `/`-separated relative path whose every segment
/// is non-empty, is not `.` or `..`, has no leading or trailing ASCII
/// whitespace and no trailing `.`, and which contains no backslash, no control
/// byte, and no percent-escape that decodes to path syntax.
///
/// # Errors
///
/// Returns `FraiseQLError::File(FileError::InvalidKey)` naming the rule the key
/// broke.
pub fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(invalid_key("Storage key must not be empty"));
    }

    let bytes = key.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x20 || b == 0x7f {
            return Err(invalid_key(
                "Invalid storage key: control characters (including NUL) are not allowed",
            ));
        }
        if b == b'\\' {
            return Err(invalid_key(
                "Invalid storage key: '\\' is not allowed; use '/' as the separator",
            ));
        }
        // A percent-escape that decodes to path syntax is rejected outright: a
        // backend that decodes the key again (Azure builds a URL from it) would
        // turn `%2e` back into `.` and re-open the aliasing this function closes.
        if b == b'%' {
            if let Some(decoded) = percent_escape_at(bytes, i) {
                if matches!(decoded, b'.' | b'/' | b'\\' | b'%')
                    || decoded < 0x20
                    || decoded == 0x7f
                {
                    return Err(invalid_key(
                        "Invalid storage key: percent-escaped path syntax is not allowed",
                    ));
                }
            }
        }
    }

    // The local backend stages resumable uploads under this reserved directory
    // (#369). A client key entering it could alias a staging file — the exact
    // collision class this function exists to prevent — so the namespace is
    // fenced off at the front door for every backend uniformly.
    if key == ".fraiseql-uploads" || key.starts_with(".fraiseql-uploads/") {
        return Err(invalid_key(
            "Invalid storage key: '.fraiseql-uploads' is a reserved namespace",
        ));
    }

    for segment in key.split('/') {
        if segment.is_empty() {
            return Err(invalid_key(
                "Invalid storage key: empty path segment (a leading, trailing or doubled '/')",
            ));
        }
        if segment == "." || segment == ".." {
            return Err(invalid_key(
                "Invalid storage key: '.' and '..' path segments are not allowed",
            ));
        }
        if segment.starts_with(char::is_whitespace)
            || segment.ends_with(char::is_whitespace)
            || segment.ends_with('.')
        {
            return Err(invalid_key(
                "Invalid storage key: a path segment must not start or end with whitespace, or \
                 end with '.'",
            ));
        }
    }

    Ok(())
}

/// Returns a well-known endpoint template for S3-compatible providers.
///
/// The `region` placeholder is substituted with the configured region.  If the
/// config already provides an explicit `endpoint`, it takes precedence.
#[cfg(any(feature = "aws-s3", test))]
#[allow(dead_code)] // Reason: only used when aws-s3 feature is enabled
fn default_s3_endpoint(backend: &str, region: Option<&str>) -> Option<String> {
    match backend {
        "r2" => {
            // R2 endpoint requires account ID via config.endpoint; no useful default.
            None
        },
        "hetzner" => {
            let r = region.unwrap_or("fsn1");
            Some(format!("https://{r}.your-objectstorage.com"))
        },
        "scaleway" => {
            let r = region.unwrap_or("fr-par");
            Some(format!("https://s3.{r}.scw.cloud"))
        },
        "ovh" => {
            let r = region.unwrap_or("gra");
            Some(format!("https://s3.{r}.perf.cloud.ovh.net"))
        },
        "exoscale" => {
            let r = region.unwrap_or("de-fra-1");
            Some(format!("https://sos-{r}.exo.io"))
        },
        "backblaze" => {
            // Backblaze B2 S3-compatible endpoint — region is the key-id region prefix.
            let r = region.unwrap_or("us-west-004");
            Some(format!("https://s3.{r}.backblazeb2.com"))
        },
        _ => None,
    }
}

/// Whether `bucket` is the ARN of an S3 Multi-Region Access Point:
/// `arn:<partition>:s3::<account>:accesspoint/<alias>`. A regional access point
/// carries a region in the fourth field; a Multi-Region one leaves it empty. Every
/// request to one is signed with `SigV4a` only, which this crate's S3 client does not
/// enable.
fn is_multi_region_access_point_arn(bucket: &str) -> bool {
    let mut fields = bucket.splitn(6, ':');
    matches!(
        (fields.next(), fields.next(), fields.next(), fields.next(), fields.next(), fields.next()),
        (Some("arn"), Some(_), Some("s3"), Some(""), Some(_), Some(resource))
            if resource.starts_with("accesspoint/")
    )
}

/// Build a `FileError::Backend` for a missing-config or unknown-backend error.
fn config_err(message: impl Into<String>) -> fraiseql_error::FraiseQLError {
    fraiseql_error::FraiseQLError::File(FileError::Backend {
        message: message.into(),
        source:  None,
    })
}

/// Creates a storage backend from a [`StorageConfig`](crate::config::StorageConfig).
///
/// S3-compatible providers (`s3`, `hetzner`, `scaleway`, `ovh`, `exoscale`,
/// `backblaze`, `r2`) each get their own enum variant but use the same underlying
/// `S3Backend` implementation. Provider-specific defaults for the endpoint URL are
/// applied when `endpoint` is not set in the config.
///
/// # Errors
///
/// Returns `FraiseQLError::File` if the backend type is unknown, the required
/// feature is not enabled, required configuration fields are missing, or `bucket`
/// names an S3 Multi-Region Access Point (`arn:<partition>:s3::<account>:accesspoint/<alias>`),
/// whose requests only `SigV4a` can sign and this crate's S3 client is built without.
pub async fn create_backend(config: &crate::config::StorageConfig) -> Result<StorageBackend> {
    if let Some(bucket) = config.bucket.as_deref().filter(|b| is_multi_region_access_point_arn(b)) {
        return Err(config_err(format!(
            "'bucket' names an S3 Multi-Region Access Point ({bucket}), which is not supported: \
             its requests can only be signed with SigV4a, and the S3 client is built without it. \
             Use a bucket name, or a regional access point ARN."
        )));
    }
    let backend_name = config.backend.as_str();

    match backend_name {
        "local" => {
            let path = config
                .path
                .as_deref()
                .ok_or_else(|| config_err("Local storage backend requires 'path' configuration"))?;
            Ok(StorageBackend::Local(LocalBackend::new(path)))
        },
        #[cfg(feature = "aws-s3")]
        "s3" => {
            let bucket = config.bucket.as_deref().ok_or_else(|| {
                config_err("AWS S3 storage backend requires 'bucket' configuration")
            })?;
            let endpoint = config.endpoint.as_deref().map(str::to_owned);
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::S3(backend))
        },
        #[cfg(feature = "aws-s3")]
        "hetzner" => {
            let bucket = config.bucket.as_deref().ok_or_else(|| {
                config_err("Hetzner Object Storage requires 'bucket' configuration")
            })?;
            let endpoint = config
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .or_else(|| default_s3_endpoint("hetzner", config.region.as_deref()));
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::Hetzner(backend))
        },
        #[cfg(feature = "aws-s3")]
        "scaleway" => {
            let bucket = config.bucket.as_deref().ok_or_else(|| {
                config_err("Scaleway Object Storage requires 'bucket' configuration")
            })?;
            let endpoint = config
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .or_else(|| default_s3_endpoint("scaleway", config.region.as_deref()));
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::Scaleway(backend))
        },
        #[cfg(feature = "aws-s3")]
        "ovh" => {
            let bucket = config
                .bucket
                .as_deref()
                .ok_or_else(|| config_err("OVH Object Storage requires 'bucket' configuration"))?;
            let endpoint = config
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .or_else(|| default_s3_endpoint("ovh", config.region.as_deref()));
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::Ovh(backend))
        },
        #[cfg(feature = "aws-s3")]
        "exoscale" => {
            let bucket = config.bucket.as_deref().ok_or_else(|| {
                config_err("Exoscale Object Storage requires 'bucket' configuration")
            })?;
            let endpoint = config
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .or_else(|| default_s3_endpoint("exoscale", config.region.as_deref()));
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::Exoscale(backend))
        },
        #[cfg(feature = "aws-s3")]
        "backblaze" => {
            let bucket = config.bucket.as_deref().ok_or_else(|| {
                config_err("Backblaze B2 storage requires 'bucket' configuration")
            })?;
            let endpoint = config
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .or_else(|| default_s3_endpoint("backblaze", config.region.as_deref()));
            let backend =
                S3Backend::new(bucket, config.region.as_deref(), endpoint.as_deref()).await;
            Ok(StorageBackend::Backblaze(backend))
        },
        #[cfg(feature = "aws-s3")]
        "r2" => {
            let bucket = config
                .bucket
                .as_deref()
                .ok_or_else(|| config_err("Cloudflare R2 requires 'bucket' configuration"))?;
            let endpoint = config.endpoint.as_deref().ok_or_else(|| {
                config_err("Cloudflare R2 requires 'endpoint' configuration (account ID in URL)")
            })?;
            let backend = S3Backend::new(bucket, config.region.as_deref(), Some(endpoint)).await;
            Ok(StorageBackend::R2(backend))
        },
        #[cfg(feature = "gcs")]
        "gcs" => {
            let bucket = config
                .bucket
                .as_deref()
                .ok_or_else(|| config_err("GCS storage backend requires 'bucket' configuration"))?;
            let backend = GcsBackend::new_with_endpoint(bucket, config.endpoint.as_deref())?;
            Ok(StorageBackend::Gcs(backend))
        },
        #[cfg(feature = "azure-blob")]
        "azure" => {
            let container = config.bucket.as_deref().ok_or_else(|| {
                config_err("Azure Blob storage requires 'bucket' (container) configuration")
            })?;
            let account = config.account_name.as_deref().ok_or_else(|| {
                config_err("Azure Blob storage requires 'account_name' configuration")
            })?;
            let backend =
                AzureBackend::new_with_endpoint(account, container, config.endpoint.as_deref())?;
            Ok(StorageBackend::Azure(backend))
        },
        #[cfg(not(feature = "aws-s3"))]
        "s3" | "hetzner" | "scaleway" | "ovh" | "exoscale" | "backblaze" | "r2" => {
            Err(config_err("S3-compatible storage backends require the 'aws-s3' feature"))
        },
        #[cfg(not(feature = "gcs"))]
        "gcs" => Err(config_err("GCS storage backend requires the 'gcs' feature")),
        #[cfg(not(feature = "azure-blob"))]
        "azure" => Err(config_err("Azure Blob storage backend requires the 'azure-blob' feature")),
        other => Err(config_err(format!("Unknown storage backend: {other}"))),
    }
}
