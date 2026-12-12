//! The Google Cloud Storage backend.
//!
//! It serves no routes of its own: a bucket on it is served by the storage API, which
//! `/health` reports as `storage`.

use crate::capability::Capability;

/// A `[storage.<name>]` section on the `gcs` backend.
#[derive(Debug)]
pub struct StorageGcs;

#[async_trait::async_trait]
impl Capability for StorageGcs {}
