use std::sync::Arc;

use anyhow::Context;
use tokio::sync::watch;
use via_btc_client::client::{reorg_window_start, BitcoinClient, DetectorWindow, HeaderUpdate};
use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
use zksync_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Core, CoreDal,
};
use zksync_types::btc_block::ReplacedBlock;

use crate::metrics::{ReorgType, METRICS};

mod metrics;

#[derive(Debug)]
pub struct ViaMainNodeReorgDetector {
    config: ViaReorgDetectorConfig,
    pool: ConnectionPool<Core>,
    btc_client: Arc<BitcoinClient>,
    headers: DetectorWindow,
}

impl ViaMainNodeReorgDetector {
    pub fn new(
        config: ViaReorgDetectorConfig,
        pool: ConnectionPool<Core>,
        btc_client: Arc<BitcoinClient>,
    ) -> Self {
        Self { config, pool, btc_client, headers: DetectorWindow::default() }
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        for kind in [ReorgType::Hard, ReorgType::Soft] {
            METRICS.reorg_type[&kind].inc_by(0);
        }
        METRICS.errors.inc_by(0);
        let mut timer = tokio::time::interval(self.config.poll_interval());
        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                biased;
                _ = stop_receiver.changed() => break,
                _ = timer.tick() => {}
            }
            if let Err(err) = self.loop_iteration().await {
                METRICS.errors.inc();
                tracing::error!("Bitcoin reorg detection or recovery failed: {err:#}");
                ViaIndexerDal::retry_displacement(&self.pool, err, timer.period(), stop_receiver.changed()).await?;
            }
        }

        tracing::info!("Stop signal received, via_main_node_reorg_detector is shutting down");
        Ok(())
    }

    async fn loop_iteration(&mut self) -> anyhow::Result<()> {
        let mut storage = self.pool.connection_tagged("via_main_node_reorg_detector").await?;
        let transaction = BTC_WATCH_OWNER.begin(&mut storage).await?;
        let reorg = self.process_chain(transaction).await?;

        // Committed detection remains visible if soft recovery is interrupted.
        // A fresh transaction rereads pending work under the owner, including after restart.
        if let Some((height, batch)) = reorg {
            if batch != 0 {
                METRICS.reorg_type[&ReorgType::Hard].set(height as usize);
                anyhow::bail!("Bitcoin recovery stopped at block {height}. Batch {batch} requires reconciliation.");
            }
            self.complete_soft_reorg(&mut storage).await?;
        }
        Ok(())
    }

    // Detection and recovery can both observe a replacement while holding the reader lock.
    // Commit that stop before reporting the original failure to the polling loop.
    async fn fail_iteration<T>(tx: Connection<'_, Core>, err: anyhow::Error) -> anyhow::Result<T> {
        if let Some(ReplacedBlock(block)) = err.downcast_ref() {
            ViaIndexerDal::commit_displacement(tx, *block).await?;
            METRICS.reorg_type[&ReorgType::Hard].set(block.height as usize);
        }
        Err(err)
    }

    async fn process_chain(
        &mut self,
        mut transaction: Connection<'_, Core>,
    ) -> anyhow::Result<Option<(i64, i64)>> {
        if let Some(pending) = transaction.via_l1_block_dal().has_reorg_in_progress().await? {
            transaction.commit().await?;
            return Ok(Some(pending));
        }
        let saved = transaction.via_indexer_dal().read_checkpoint("via_btc_watch").await?;
        let Some(height) = transaction.via_indexer_dal().get_or_seed_detector_tip(saved).await?
        else {
            return Ok(None);
        };
        let window = self.config.reorg_window();
        let first = reorg_window_start(height, window);
        let rows = transaction.via_l1_block_dal().list_l1_blocks(first, window).await?;
        let (start, displaced) = match self
            .headers
            .check(&self.btc_client, &self.config, first..=height, &rows, saved)
            .await
        {
            Err(err) => return Self::fail_iteration(transaction, err).await,
            Ok(HeaderUpdate::ReplacedFrom { height, displaced }) => (height, displaced),
            Ok(HeaderUpdate::Append(blocks)) => {
                for (number, hash) in blocks {
                    transaction
                        .via_l1_block_dal()
                        .insert_l1_block(number, hash.to_string())
                        .await?;
                }
                transaction.commit().await?;
                return Ok(None);
            }
        };

        let result = async {
            let batch = transaction
                .via_l1_block_dal()
                .list_l1_batches_with_priority_txs(start.try_into()?)
                .await?
                .unwrap_or(0);
            transaction.via_l1_block_dal().insert_reorg_metadata(start, batch).await?;
            transaction.commit().await?;
            Ok::<_, anyhow::Error>(batch)
        }
        .await;
        let batch = match displaced {
            Some(block) => result.context(ReplacedBlock(block))?,
            None => result?,
        };
        Ok(Some((start, batch)))
    }

    async fn complete_soft_reorg(&self, storage: &mut Connection<'_, Core>) -> anyhow::Result<()> {
        let mut transaction = BTC_WATCH_OWNER.begin(storage).await?;
        let Some((first_removed_height, 0)) = transaction.via_l1_block_dal().has_reorg_in_progress().await? else {
            return Ok(());
        };
        let saved = transaction
            .via_indexer_dal()
            .read_checkpoint("via_btc_watch")
            .await?
            .context("Bitcoin recovery stopped. Missing reader checkpoint.")?;
        if let Err(error) = saved.ensure_unaffected(first_removed_height) {
            // The reader can record a displaced checkpoint before the detector sees any batch.
            METRICS.reorg_type[&ReorgType::Hard].set(first_removed_height as usize);
            return Err(error);
        }
        if let Err(err) = self.btc_client.confirm_progress(Some(saved), saved, 0).await {
            return Self::fail_iteration(transaction, err).await;
        }
        transaction.via_indexer_dal().ensure_watch_coverage(Some(saved.block.height)).await?;
        let canonical_boundary = first_removed_height - 1;
        let boundary = transaction
            .via_l1_block_dal()
            .recovery_boundary(canonical_boundary, self.config.reorg_window())
            .await?;
        if boundary.block != saved.through() {
            self.btc_client.confirm_checkpoint(boundary).await?;
        }
        transaction.via_l1_block_dal().delete_l1_blocks(canonical_boundary).await?;
        transaction.via_l1_block_dal().delete_l1_reorg(canonical_boundary).await?;
        // Sparse headers can hide a fork before the first mismatch. Only the scanned prefix is proved.
        // Check for independent executions imported before external writers took the watch lock.
        let first_unread = i64::from(saved.block.height) + 1;
        let affected = transaction
            .via_l1_block_dal()
            .list_l1_batches_with_priority_txs(first_unread.try_into()?)
            .await?;
        if let Some(batch) = affected {
            METRICS.reorg_type[&ReorgType::Hard].set(first_removed_height as usize);
            anyhow::bail!(
                "Bitcoin recovery stopped. Checkpoint {}, first header mismatch {first_removed_height}. \
                 An executed priority transaction needs reconciliation (batch {batch}, zero if unassigned).",
                saved.block.height
            );
        }
        // Startup can return an unfinished execution to pending between the two checks above.
        transaction.via_indexer_dal().ensure_watch_coverage(Some(saved.block.height)).await?;
        transaction.commit().await?;
        METRICS.reorg_type[&ReorgType::Soft].set(first_removed_height as usize);
        tracing::info!("Soft reorg handled successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::{hashes::Hash, BlockHash};
    use via_btc_client::types::NodeAuth;
    use zksync_config::configs::via_btc_client::ViaBtcClientConfig;
    use zksync_types::btc_block::{BitcoinBlock, ScanCheckpoint};

    use super::*;

    #[tokio::test]
    async fn recovery_keeps_the_marker_when_a_safe_boundary_is_not_proved() -> anyhow::Result<()> {
        let client = Arc::new(BitcoinClient::new(
            "http://127.0.0.1:0",
            NodeAuth::None,
            ViaBtcClientConfig::for_tests(),
        )?);
        let hash = BlockHash::all_zeros();
        let later = BitcoinBlock { height: 3, hash };
        let dependent = ScanCheckpoint { required: Some(later), ..ScanCheckpoint::at(1, hash) };
        for saved in [
            None,
            Some(ScanCheckpoint::at(0, hash)),
            Some(ScanCheckpoint::at(3, hash)),
            Some(dependent),
        ] {
            METRICS.reorg_type[&ReorgType::Hard].set(0);
            let pool = ConnectionPool::<Core>::test_pool().await;
            let mut storage = pool.connection().await?;
            if let Some(position) = saved {
                storage.via_indexer_dal().init_checkpoint("via_btc_watch", position).await?;
            }
            storage.via_l1_block_dal().insert_l1_block(3, hash.to_string()).await?;
            storage.via_l1_block_dal().insert_reorg_metadata(3, 0).await?;
            let detector = ViaMainNodeReorgDetector::new(
                ViaReorgDetectorConfig { poll_interval_ms: 60_000 },
                pool.clone(),
                client.clone(),
            );
            let error = detector.complete_soft_reorg(&mut storage).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("checkpoint")
                    || error.to_string().contains("Saved work")
            );
            assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((3, 0)));
            let expected = if saved.is_some_and(|s| s.through().height >= 3) { 3 } else { 0 };
            assert_eq!(METRICS.reorg_type[&ReorgType::Hard].get(), expected);
            assert_eq!(
                storage.via_l1_block_dal().get_last_l1_block().await?,
                Some((3, hash.to_string()))
            );
        }
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut storage = pool.connection().await?;
        let tx = BTC_WATCH_OWNER.begin(&mut storage).await?;
        let replaced = BitcoinBlock { height: 7, hash };
        let err = ViaMainNodeReorgDetector::fail_iteration::<()>(tx, replaced.replaced())
            .await
            .unwrap_err();
        assert_eq!(err.downcast::<ReplacedBlock>()?.0, replaced);
        assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((7, 0)));
        assert_eq!(METRICS.reorg_type[&ReorgType::Hard].get(), 7);
        Ok(())
    }
}
