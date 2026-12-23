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

    /// The caller can recheck the same position after slow proof or network work.
    pub async fn synchronized_checkpoint(
        &self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<Option<ScanCheckpoint>> {
        let Some(saved) = storage.via_indexer_dal().ready_watch_checkpoint().await? else {
            return Ok(None);
        };
        let tip = self.btc_client.verified_tip(saved).await;
        let tip = storage.via_indexer_dal().retain_displacement(tip).await?;
        Ok((tip.checked_sub(self.confirmations) == Some(u64::from(saved.block.height)))
            .then_some(saved))
    }
}
