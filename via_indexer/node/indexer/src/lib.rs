mod message_processors;
mod metrics;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod withdrawal_restart;

use std::time::Duration;

use anyhow::Context;
use metrics::METRICS;
use tokio::sync::watch;
// re-export via_btc_client types
pub use via_btc_client::types::BitcoinNetwork;
use via_btc_client::{
    client::CheckpointStatus,
    indexer::{BitcoinInscriptionIndexer, UpgradeScanMode, WithdrawalScanMode},
};
use via_indexer_dal::{
    via_indexer_dal::{ViaIndexerDal, HISTORY_OWNER},
    Connection, ConnectionPool, Indexer, IndexerDal,
};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::btc_block::ReplacedBlock;

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 100;

#[derive(Debug)]
pub struct L1Indexer {
    poll_interval: Duration,
    indexer: BitcoinInscriptionIndexer,
    pool: ConnectionPool<Indexer>,
}

impl L1Indexer {
    pub fn new(
        config: ViaBtcWatchConfig,
        indexer: BitcoinInscriptionIndexer,
        pool: ConnectionPool<Indexer>,
    ) -> Self {
        Self {
            poll_interval: config.poll_interval(),
            indexer: indexer.with_withdrawal_mode(WithdrawalScanMode::Required),
            pool,
        }
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.poll_interval);

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                biased;
                _ = stop_receiver.changed() => break,
                _ = timer.tick() => {}
            }

            let storage = self.pool.connection_tagged(Self::module_name()).await?;
            if let Err(err) = self.loop_iteration(storage).await {
                if err.is::<ReplacedBlock>() {
                    return Err(ViaIndexerDal::retry_displacement(
                        &self.pool, err, self.poll_interval, stop_receiver.changed(),
                    ).await);
                }
                tracing::error!("Failed to process new blocks: {err:#}");
            }
        }

        tracing::info!("Stop signal received, L1 indexer is shutting down");
        Ok(())
    }

    // Returning the connection flushes a failed transaction's rollback and releases the history lock.
    async fn loop_iteration(&mut self, mut storage: Connection<'_, Indexer>) -> anyhow::Result<()> {
        let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
        let module = Self::module_name();
        let saved = transaction
            .via_indexer_dal()
            .read_checkpoint(module)
            .await?
            .context("Missing history checkpoint during scan")?;
        let height = saved.block.height;
        METRICS.last_indexed_block_number.set(height as usize);
        let check = self.indexer.client().check_checkpoint(saved).await;
        METRICS.report_tip(&check);
        let start = match check? {
            CheckpointStatus::Active(start) => start,
            CheckpointStatus::Replaced(block) => {
                ViaIndexerDal::commit_displacement(transaction, module, saved, block).await?;
                return Err(block.replaced());
            }
        };
        let end = start.end_height(0, L1_BLOCKS_CHUNK);
        if end <= height {
            transaction.commit().await?;
            return Ok(());
        }
        let wallets = transaction.via_indexer_dal().wallets_at(height).await?;
        self.indexer.update_system_wallets(wallets);
        let staged: anyhow::Result<_> = async {
            let scan = self.indexer.scan(start, end, UpgradeScanMode::Ignore).await?;
            let mut effects = transaction.start_transaction().await?;
            message_processors::store_payments(&mut effects, &scan).await?;
            effects
                .via_indexer_dal()
                .advance_checkpoint(module, scan.checkpoint, &scan.wallets)
                .await?;
            self.indexer.client().confirm_progress(Some(saved), scan.checkpoint, 0).await?;
            effects.commit().await?;
            Ok(scan.checkpoint.block.height)
        }
        .await;
        if let Some(ReplacedBlock(block)) = staged.as_ref().err().and_then(|err| err.downcast_ref())
        {
            ViaIndexerDal::commit_displacement(transaction, module, saved, *block).await?;
        } else {
            transaction.commit().await?;
        }
        let last = staged?;
        METRICS.last_indexed_block_number.set(last as usize);
        tracing::info!("Indexed Bitcoin blocks {} to {last}", height + 1);
        Ok(())
    }

    pub fn module_name() -> &'static str {
        "l1_indexer"
    }
}
