//! Image renders over stored objects: `/storage/v1/render`.

#[cfg(feature = "storage-transforms")]
use super::ServeCx;
use crate::capability::Capability;

/// The render route of the storage API.
#[derive(Debug)]
pub struct StorageTransforms;

#[async_trait::async_trait]
impl Capability for StorageTransforms {
    #[cfg(feature = "storage-transforms")]
    fn configured(&self, cx: &ServeCx<'_>) -> bool {
        cx.server.storage_state.is_some()
    }
}
