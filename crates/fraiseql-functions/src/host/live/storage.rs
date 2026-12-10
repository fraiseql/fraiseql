//! Object storage for the host: the store a function reaches, and the raw sink the host
//! itself writes to.
//!
//! The two are separate traits on purpose. A [`FunctionStorage`] stores and fetches on
//! behalf of one invocation's identity, under the storage rules: the bucket's write and
//! read rules, the owner-or-admin rule on an overwrite, the size and content-type limits
//! and the tenant objects are scoped to. A [`StorageBackend`] is a raw sink with no
//! identity, for what the host stores itself, such as an inbound message's attachments.
//! A [`LiveHostContext`](super::LiveHostContext) holds only a [`FunctionStorage`], so a
//! raw sink cannot be handed to a function as its storage.
//!
//! A store installs as a function's storage when it is a [`FunctionStorage`]:
//!
//! ```
//! use std::{future::Future, pin::Pin, sync::Arc};
//!
//! use fraiseql_error::Result;
//! use fraiseql_functions::host::{
//!     DownloadUrlRequest,
//!     live::{LiveHostContext, storage::FunctionStorage},
//! };
//!
//! struct Store;
//!
//! impl FunctionStorage for Store {
//!     fn get(&self, _: &str, _: &str, _: Option<&str>) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>> {
//!         Box::pin(std::future::ready(Ok(Vec::new())))
//!     }
//!     fn put(
//!         &self, _: &str, _: &str, _: &[u8], _: &str, _: Option<&str>,
//!     ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
//!         Box::pin(std::future::ready(Ok(())))
//!     }
//!     fn download_url<'a>(
//!         &'a self, _: &'a DownloadUrlRequest,
//!     ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
//!         Box::pin(std::future::ready(Ok(String::new())))
//!     }
//! }
//!
//! fn install(host: LiveHostContext) -> LiveHostContext {
//!     host.with_storage(Arc::new(Store))
//! }
//! ```
//!
//! and the same store, a raw sink instead, does not, for want of that trait (`E0277`).
//! Nothing turns a [`StorageBackend`] into a [`FunctionStorage`]:
//!
//! ```compile_fail,E0277
//! use std::{future::Future, pin::Pin, sync::Arc};
//!
//! use fraiseql_error::Result;
//! use fraiseql_functions::host::live::{LiveHostContext, storage::StorageBackend};
//!
//! struct Store;
//!
//! impl StorageBackend for Store {
//!     fn get(&self, _: &str, _: &str) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>> {
//!         Box::pin(std::future::ready(Ok(Vec::new())))
//!     }
//!     fn put(
//!         &self, _: &str, _: &str, _: &[u8], _: &str,
//!     ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
//!         Box::pin(std::future::ready(Ok(())))
//!     }
//! }
//!
//! fn install(host: LiveHostContext) -> LiveHostContext {
//!     host.with_storage(Arc::new(Store))
//! }
//! ```

use std::{future::Future, pin::Pin};

use fraiseql_error::Result;

/// The object store one invocation reaches, under that invocation's identity.
///
/// `tenant` is the tenant the guest asked for: `None` when it named none. What the store
/// makes of it is the store's rule; the server's refuses a tenant from an identity pinned
/// to one, gives a global identity that names none the default tenant, and holds a named
/// tenant to the tenant registry when the tenancy runtime is on.
pub trait FunctionStorage: Send + Sync {
    /// Fetch `key` from `bucket`.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the object is missing or the identity may not read it (one
    /// answer for both), if the request is refused, or if the store fails.
    fn get(
        &self,
        bucket: &str,
        key: &str,
        tenant: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>>;

    /// Store `body` as `key` in `bucket`.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the identity may not write the object, if the request is
    /// refused, or if the store fails.
    fn put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
        tenant: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;

    /// Mint a short-lived download URL for `request`'s object.
    ///
    /// The bucket's read rule is not applied: the function's own check is the decision.
    /// The server's store confines the mint instead, to a bucket that names the
    /// function, to the bucket's lifetime cap and to the identity's tenant.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the bucket does not name the function, the lifetime or filename
    /// is refused, the tenant is refused, or the backend does not sign links.
    fn download_url<'a>(
        &'a self,
        request: &'a crate::host::DownloadUrlRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;
}

/// A raw object sink with no identity, for what the host stores itself.
///
/// Not a function's storage: see the [module docs](self).
pub trait StorageBackend: Send + Sync {
    /// Retrieve an object from storage.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the object does not exist or an I/O error occurs.
    fn get(
        &self,
        bucket: &str,
        key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>>;

    /// Store an object to storage.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the write fails.
    fn put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;
}

/// Mock storage for testing: a [`FunctionStorage`] that records the tenant each call
/// named, and a [`StorageBackend`].
#[cfg(test)]
pub struct MockStorageBackend {
    /// The tenant each [`FunctionStorage`] call named, in order.
    pub tenants: std::sync::Mutex<Vec<Option<String>>>,
    /// Storage data: bucket -> key -> bytes
    data: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, std::collections::HashMap<String, Vec<u8>>>,
        >,
    >,
}

#[cfg(test)]
impl MockStorageBackend {
    /// Create a new mock storage backend.
    #[must_use]
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            tenants: std::sync::Mutex::new(Vec::new()),
            data:    std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    /// Store data directly (for test setup).
    ///
    /// # Panics
    ///
    /// Panics if the internal Mutex is poisoned.
    pub fn store(&self, bucket: &str, key: &str, data: Vec<u8>) {
        let mut storage = self.data.lock().expect("storage lock poisoned");
        storage.entry(bucket.to_string()).or_default().insert(key.to_string(), data);
    }

    /// Retrieve stored data (for test verification).
    ///
    /// # Panics
    ///
    /// Panics if the internal Mutex is poisoned.
    #[must_use]
    pub fn get_stored(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        let storage = self.data.lock().expect("storage lock poisoned");
        storage.get(bucket).and_then(|bucket_data| bucket_data.get(key)).cloned()
    }
}

#[cfg(test)]
impl StorageBackend for MockStorageBackend {
    fn get(
        &self,
        bucket: &str,
        key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let storage = self.data.clone();

        Box::pin(async move {
            let data = storage.lock().expect("storage lock poisoned");
            data.get(&bucket)
                .and_then(|bucket_data| bucket_data.get(&key))
                .cloned()
                .ok_or_else(|| {
                    fraiseql_error::FraiseQLError::File(fraiseql_error::FileError::NotFound {
                        id: format!("{bucket}/{key}"),
                    })
                })
        })
    }

    fn put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        _content_type: &str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let body = body.to_vec();
        let storage = self.data.clone();

        Box::pin(async move {
            let mut data = storage.lock().expect("storage lock poisoned");
            data.entry(bucket).or_default().insert(key, body);
            Ok(())
        })
    }
}

#[cfg(test)]
impl FunctionStorage for MockStorageBackend {
    fn get(
        &self,
        bucket: &str,
        key: &str,
        tenant: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + '_>> {
        self.tenants
            .lock()
            .expect("tenants lock poisoned")
            .push(tenant.map(str::to_owned));
        StorageBackend::get(self, bucket, key)
    }

    fn put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
        tenant: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        self.tenants
            .lock()
            .expect("tenants lock poisoned")
            .push(tenant.map(str::to_owned));
        StorageBackend::put(self, bucket, key, body, content_type)
    }

    fn download_url<'a>(
        &'a self,
        request: &'a crate::host::DownloadUrlRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        self.tenants.lock().expect("tenants lock poisoned").push(request.tenant.clone());
        Box::pin(std::future::ready(Ok(format!(
            "https://store.test/{}/{}?expires={}",
            request.bucket, request.key, request.expires_in_secs
        ))))
    }
}
