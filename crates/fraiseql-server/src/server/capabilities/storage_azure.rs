//! The Azure Blob Storage backend.
//!
//! It serves no routes of its own: a container on it is served by the storage API, which
//! `/health` reports as `storage`.

use crate::capability::Capability;

/// A `[storage.<name>]` section on the `azure` backend.
#[derive(Debug)]
pub struct StorageAzure;

#[async_trait::async_trait]
impl Capability for StorageAzure {}
