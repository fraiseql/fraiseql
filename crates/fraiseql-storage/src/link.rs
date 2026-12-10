//! Download links a function mints for one object.
//!
//! A function answering a request decides, with its own check under the caller's
//! identity, whether the caller may download an object, and mints a short-lived link to
//! it. The bucket's read rule is not applied to the mint: the function's check is the
//! decision. So the mint is confined instead:
//!
//! - the bucket names the functions it trusts to decide (`link_functions`), and a function it does
//!   not name is refused;
//! - the link lives at most the bucket's `link_max_secs`, by default [`DEFAULT_LINK_MAX_SECS`], and
//!   never longer than [`LINK_MAX_SECS_CEILING`];
//! - the object is in the tenant the caller of [`StorageState::download_url`] resolved, which the
//!   server holds to the invoking identity's tenant rules;
//! - the link always answers `Content-Disposition: attachment`, so a browser saves the object
//!   rather than rendering it, as the storage API's own downloads do by default.
//!
//! Nothing is read: a link to a missing object is minted, and the store answers it with
//! a not-found. Only the S3-compatible backends sign links.

use std::time::Duration;

use crate::{
    routes::StorageState,
    service::{StorageRefusal, check_key},
    tenant::ObjectTenant,
};

/// The longest a link lives when the bucket sets no `link_max_secs`: five minutes.
pub const DEFAULT_LINK_MAX_SECS: u64 = 300;

/// The longest any bucket may let a link live: one hour.
pub const LINK_MAX_SECS_CEILING: u64 = 3600;

/// The longest a download filename may be, in bytes.
const MAX_FILENAME_BYTES: usize = 255;

/// One download link, as [`StorageState::download_url`] takes it.
#[derive(Debug)]
pub struct DownloadLink<'a> {
    /// The bucket the object is in.
    pub bucket:          &'a str,
    /// The object's key in that bucket.
    pub key:             &'a str,
    /// The function minting the link, which the bucket must name.
    pub function:        &'a str,
    /// How long the link lives, in seconds.
    pub expires_in_secs: u64,
    /// The name a browser saves the download as, if given.
    pub filename:        Option<&'a str>,
}

impl StorageState {
    /// A presigned download URL for `link`'s object in `tenant`.
    ///
    /// In order: the key's safety, the bucket, the bucket naming the function, the
    /// lifetime against the bucket's cap and the filename. Nothing is signed before all
    /// of them pass.
    ///
    /// # Errors
    ///
    /// A [`StorageRefusal`] saying which rule refused, or
    /// [`Backend`](StorageRefusal::Backend) when the backend does not sign links or
    /// signing fails.
    pub async fn download_url(
        &self,
        tenant: &ObjectTenant,
        link: DownloadLink<'_>,
    ) -> Result<crate::PresignedUrl, StorageRefusal> {
        check_key(link.key)?;
        let buckets = self.buckets.load();
        let bucket = buckets.get(link.bucket).ok_or(StorageRefusal::BucketNotFound)?;
        if !bucket.link_functions.iter().any(|name| name == link.function) {
            return Err(StorageRefusal::LinkNotGranted);
        }
        let max_secs = bucket.link_max_secs.unwrap_or(DEFAULT_LINK_MAX_SECS);
        if link.expires_in_secs == 0 || link.expires_in_secs > max_secs {
            return Err(StorageRefusal::LinkExpiry {
                requested: link.expires_in_secs,
                max_secs,
            });
        }
        let disposition = content_disposition(link.filename)?;
        let object_key = tenant.backend_key(link.bucket, link.key);
        self.backend
            .presign_download(
                &object_key,
                Duration::from_secs(link.expires_in_secs),
                Some(&disposition),
            )
            .await
            .map_err(StorageRefusal::Backend)
    }
}

/// The `Content-Disposition` a link answers with: always `attachment`, naming
/// `filename` when given.
///
/// A filename is carried quoted, so it must be printable ASCII without a quote, a
/// backslash, a path separator or a semicolon, and at most [`MAX_FILENAME_BYTES`].
fn content_disposition(filename: Option<&str>) -> Result<String, StorageRefusal> {
    let Some(name) = filename else {
        return Ok("attachment".to_owned());
    };
    if name.is_empty() || name.len() > MAX_FILENAME_BYTES {
        return Err(StorageRefusal::InvalidFilename(format!(
            "a filename is 1 to {MAX_FILENAME_BYTES} bytes"
        )));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(' '..='~').contains(c) || matches!(c, '"' | '\\' | '/' | ';'))
    {
        return Err(StorageRefusal::InvalidFilename(format!(
            "a filename is printable ASCII without quotes, backslashes, slashes or \
             semicolons; it contains {bad:?}"
        )));
    }
    Ok(format!("attachment; filename=\"{name}\""))
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;
