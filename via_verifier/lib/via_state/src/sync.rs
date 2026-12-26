use std::sync::Arc;

use via_btc_client::traits::BitcoinOps;
use via_verifier_dal::{Connection, Verifier, VerifierDal};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::btc_block::ScanCheckpoint;

#[derive(Debug, Clone)]
pub struct ViaState {
    btc_client: Arc<dyn BitcoinOps>,
    confirmations: u64,
}

impl ViaState {
    pub fn new(btc_client: Arc<dyn BitcoinOps>, config: ViaBtcWatchConfig) -> Self {
        Self { btc_client, confirmations: config.block_confirmations }
    }

    /// Callers holding database locks must roll back staged writes before saving a replacement.
    pub async fn is_caught_up(&self, saved: ScanCheckpoint) -> anyhow::Result<bool> {
        let tip = self.btc_client.verified_tip(saved).await?;
        Ok(saved.is_caught_up(tip, self.confirmations))
    }

    /// The caller can recheck the same position after slow proof or network work.
    pub async fn synchronized_checkpoint(
        &self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<Option<ScanCheckpoint>> {
        self.synchronized_checkpoint_until(storage, std::future::pending::<()>()).await
    }

    /// Shutdown may interrupt reads, but confirmed displacement must survive restart.
    pub async fn synchronized_checkpoint_until(
        &self,
        storage: &mut Connection<'_, Verifier>,
        stop: impl std::future::Future,
    ) -> anyhow::Result<Option<ScanCheckpoint>> {
        let check = async {
            let Some(saved) = storage.via_indexer_dal().ready_watch_checkpoint().await? else {
                return Ok(None);
            };
            Ok(self.is_caught_up(saved).await?.then_some(saved))
        };
        let result = tokio::select! {
            biased;
            result = check => result,
            _ = stop => return Ok(None),
        };
        storage.via_indexer_dal().retain_displacement(result).await
    }
}
