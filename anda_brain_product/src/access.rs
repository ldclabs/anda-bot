//! Coherence between conversations and the Bot's native memory epoch.
use super::Host;
use anda_core::BoxError;

#[derive(Clone)]
pub struct MemoryEpoch(pub u64);

pub struct MemoryAccess {
    /// Readers (new sessions) hold a shared read lock; native mutations hold
    /// the exclusive write lock so concurrent session startups never serialize.
    pub gate: tokio::sync::RwLock<()>,
    pub host: Host,
}
impl MemoryAccess {
    pub fn new(host: Host) -> Self {
        Self {
            gate: tokio::sync::RwLock::new(()),
            host,
        }
    }
    /// The caller holds `gate` (read or write) across capture/read or a native commit.
    pub async fn epoch_locked(&self) -> Result<u64, BoxError> {
        let space = self.host.space().await?;
        if !space.product_available() {
            return Err("memory_change_pending".into());
        }
        Ok(space.product_epoch())
    }
}
