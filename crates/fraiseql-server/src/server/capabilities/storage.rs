//! Object storage: the `/storage/v1` routes, the `local` backend, quotas and the key rules,
//! which every build has. The remote backends are capabilities of their own.

use super::ServeCx;
use crate::capability::Capability;

/// `[storage.<name>]` in the server configuration.
#[derive(Debug)]
pub struct Storage;

#[async_trait::async_trait]
impl Capability for Storage {
    fn configured(&self, cx: &ServeCx<'_>) -> bool {
        cx.server.storage_state.is_some()
    }
}
