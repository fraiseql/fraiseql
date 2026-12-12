//! The S3 storage backend, and the S3-compatible providers that share its client.
//!
//! It serves no routes of its own: a bucket on it is served by the storage API, which
//! `/health` reports as `storage`.

use crate::capability::Capability;

/// A `[storage.<name>]` section on an S3-compatible backend.
#[derive(Debug)]
pub struct StorageS3;

#[async_trait::async_trait]
impl Capability for StorageS3 {}
