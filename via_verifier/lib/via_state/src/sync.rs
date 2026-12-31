use std::{sync::Arc, time::Duration};

use via_btc_client::{client::HEAD_MAX_AGE, traits::BitcoinOps};
use via_verifier_dal::{Connection, Verifier, VerifierDal};
use zksync_types::btc_block::ScanCheckpoint;

#[derive(Debug, Clone)]
pub struct ViaState {
    btc_client: Arc<dyn BitcoinOps>,
}

impl ViaState {
    pub fn new(btc_client: Arc<dyn BitcoinOps>) -> Self {
        Self { btc_client }
    }

    /// Ask Bitcoin again right before a signature, a saved verdict or a broadcast.
    /// A mismatch only means waiting. The reader decides whether a block was replaced.
    pub async fn is_current(&self, saved: ScanCheckpoint) -> anyhow::Result<bool> {
        Ok(self.btc_client.head(Duration::ZERO).await?.is_at(saved))
    }

    /// The saved position when work may start from it. The caller checks it again before acting.
    pub async fn synchronized_checkpoint(
        &self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<Option<ScanCheckpoint>> {
        let Some(saved) = storage.via_indexer_dal().ready_watch_checkpoint().await? else {
            return Ok(None);
        };
        Ok(self.btc_client.head(HEAD_MAX_AGE).await?.is_at(saved).then_some(saved))
    }
}
