use std::{ops::Mul, sync::Arc};

use anyhow::Context;
use via_btc_client::client::BitcoinClient;
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    Verifier, VerifierDal,
};
use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
use zksync_dal::{Connection, ConnectionPool};
use zksync_types::btc_block::ReplacedBlock;

use crate::metrics::METRICS;

mod metrics;

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct ViaVerifierBlockReverter {
    config: ViaReorgDetectorConfig,
    client: Arc<BitcoinClient>,
    pool: ConnectionPool<Verifier>,
}

impl ViaVerifierBlockReverter {
    pub fn new(
        pool: ConnectionPool<Verifier>,
        config: ViaReorgDetectorConfig,
        client: Arc<BitcoinClient>,
    ) -> Self {
        METRICS.revert.inc_by(0);

        Self { config, pool, client }
    }

    pub async fn run(
        mut self,
        mut stop_receiver: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.config.poll_interval().mul(2));
        let pool = self.pool.clone();

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = pool
                .connection_tagged("via verifier block reverter")
                .await?;
            match self.loop_iteration(&mut storage).await {
                Ok(()) => { /* everything went fine */ }
                Err(err) => {
                    METRICS.errors.inc();
                    tracing::error!("Verifier block reverter failed: {err:#}");
                    drop(storage);
                    ViaIndexerDal::retry_displacement(&pool, err, timer.period(), stop_receiver.changed()).await?;
                }
            }
        }

        tracing::info!("Stop signal received, via_verifier_block_reverter is shutting down");
        Ok(())
    }

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<()> {
        // Check without locks first: without reorg, loop never waits for scan.
        if storage
            .via_l1_block_dal()
            .has_reorg_in_progress()
            .await?
            .is_none()
        {
            return Ok(());
        }
        let mut transaction = BTC_WATCH_OWNER.begin(storage).await?;
        transaction
            .via_indexer_dal()
            .lock_withdrawal_invalidation()
            .await?;

        // Check again under locks, because another task may have handled reorg meanwhile.
        let Some((l1_block_number, l1_batch_number)) = transaction
            .via_l1_block_dal()
            .has_reorg_in_progress()
            .await?
        else {
            return Ok(());
        };

        // Only detector headers beyond every consumed block are disposable.
        // Replaying a vote or a payment cannot prove what a signer already used.
        let saved = transaction
            .via_indexer_dal()
            .read_checkpoint("via_btc_watch")
            .await?
            .context("Bitcoin recovery stopped. Missing verifier checkpoint.")?;
        saved.ensure_unaffected(l1_block_number)?;
        anyhow::ensure!(
            l1_batch_number == 0,
            "Bitcoin recovery stopped. Batch {l1_batch_number} is affected beyond the verifier checkpoint."
        );
        transaction.via_indexer_dal().ensure_watch_coverage(Some(saved.block.height)).await?;
        if let Err(err) = self.client.confirm_progress(Some(saved), saved, 0).await {
            let replaced = err.downcast::<ReplacedBlock>()?;
            ViaIndexerDal::commit_displacement(transaction, replaced.0).await?;
            return Err(replaced.into());
        }
        let keep = l1_block_number - 1;
        let boundary = transaction
            .via_l1_block_dal()
            .recovery_boundary(keep, self.config.reorg_window())
            .await?;
        if boundary.block != saved.through() {
            self.client.confirm_checkpoint(boundary).await?;
        }
        transaction.via_l1_block_dal().delete_l1_blocks(keep).await?;
        transaction.via_l1_block_dal().delete_l1_reorg(keep).await?;
        transaction.commit().await?;
        METRICS.revert.inc();
        tracing::info!("Discarded unconsumed Bitcoin headers after block {keep}");
        Ok(())
    }
}
