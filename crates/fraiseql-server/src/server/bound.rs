//! The addresses a running server bound.

use std::{
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

/// The addresses a server listens on, as it bound them: read from a handle taken before the
/// server is moved into its serve call, and filled in when each listener binds.
///
/// A configuration may name port `0`, the system's choice; this is how a caller learns the
/// port that was chosen. Choosing a free port by binding a socket and releasing it is not
/// the same: another process can bind that port before the server does.
#[derive(Clone, Debug, Default)]
pub struct BoundAddresses {
    pub(super) http:   Arc<OnceLock<SocketAddr>>,
    #[cfg(feature = "arrow")]
    pub(super) flight: Arc<OnceLock<SocketAddr>>,
}

/// How often [`BoundAddresses`] looks again while it waits.
const POLL: Duration = Duration::from_millis(20);

impl BoundAddresses {
    /// The HTTP address, once the server's listener is bound.
    #[must_use]
    pub fn http(&self) -> Option<SocketAddr> {
        self.http.get().copied()
    }

    /// The Arrow Flight address, once Flight is bound. Never set on an entry point that
    /// serves no Flight, nor when Flight could not bind.
    #[cfg(feature = "arrow")]
    #[must_use]
    pub fn flight(&self) -> Option<SocketAddr> {
        self.flight.get().copied()
    }

    /// The HTTP address, waiting for it up to `within`; `None` if it is not bound by then.
    pub async fn http_within(&self, within: Duration) -> Option<SocketAddr> {
        wait(&self.http, within).await
    }

    /// The Arrow Flight address, waiting for it up to `within`; `None` if it is not bound by
    /// then.
    #[cfg(feature = "arrow")]
    pub async fn flight_within(&self, within: Duration) -> Option<SocketAddr> {
        wait(&self.flight, within).await
    }
}

/// The value of `cell`, polled until it is set or `within` has passed.
async fn wait(cell: &OnceLock<SocketAddr>, within: Duration) -> Option<SocketAddr> {
    tokio::time::timeout(within, async {
        loop {
            if let Some(addr) = cell.get() {
                return *addr;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .ok()
}
