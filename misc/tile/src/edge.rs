//! Single-threaded Tokio boundary helper for async edge tiles (`net`, `chain`, `mgmt`).

use std::future::Future;

use crate::error::TileError;

/// Local single-threaded Tokio runtime confined inside an async boundary tile.
///
/// Keeps third-party async crates (`libp2p`, `quinn`, `blokli-client`, `axum`) isolated at the
/// topology boundary while core protocol tiles remain synchronous Rust.
#[derive(Debug)]
pub struct EdgeTokioRuntime {
    name: String,
    runtime: tokio::runtime::Runtime,
}

impl EdgeTokioRuntime {
    /// Creates a single-threaded Tokio runtime (`current_thread`) with I/O and time drivers enabled.
    ///
    /// # Errors
    /// Returns [`TileError::RuntimeInit`] if OS reactor creation fails.
    pub fn try_new(name: &str) -> Result<Self, TileError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| TileError::RuntimeInit {
                context: format!("edge tokio runtime '{name}'"),
                reason: err.to_string(),
            })?;
        Ok(Self {
            name: name.to_owned(),
            runtime,
        })
    }

    /// Returns the name of this boundary runtime.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Drives `future` to completion on this single-threaded boundary runtime.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Returns a handle for spawning local boundary tasks onto this runtime.
    #[must_use]
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_tokio_runtime_drives_local_future() {
        let rt = EdgeTokioRuntime::try_new("net-test").expect("create edge runtime");
        assert_eq!(rt.name(), "net-test");
        let val = rt.block_on(async {
            tokio::task::yield_now().await;
            42u32
        });
        assert_eq!(val, 42);
    }
}
