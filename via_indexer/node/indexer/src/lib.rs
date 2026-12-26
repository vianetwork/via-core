mod message_processors;
mod metrics;
mod recovery;
mod startup;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod withdrawal_restart;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use metrics::METRICS;
use tokio::sync::watch;
// re-export via_btc_client types
pub use via_btc_client::types::BitcoinNetwork;
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{ActiveCheckpoint, BitcoinClient, CheckpointStatus},
    indexer::{BitcoinInscriptionIndexer, UpgradeScanMode, WithdrawalScanMode},
};
use via_indexer_dal::{
    via_indexer_dal::{History, ViaIndexerDal, HISTORY_OWNER},
    Connection, ConnectionPool, Indexer, IndexerDal,
};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::btc_block::{ReplacedBlock, ScanCheckpoint};

#[derive(Debug, thiserror::Error)]
#[error("Bitcoin history paused for replay")]
struct ReplayPending;

const MODULE: &str = "l1_indexer";

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 100;

#[derive(Debug)]
pub struct L1Indexer {
    poll_interval: Duration,
    client: Arc<BitcoinClient>,
    pool: ConnectionPool<Indexer>,
}

impl L1Indexer {
    pub async fn new(
        config: ViaBtcWatchConfig,
        bootstrap: ViaBootstrap,
        client: Arc<BitcoinClient>,
        pool: ConnectionPool<Indexer>,
    ) -> anyhow::Result<Self> {
        startup::initialize(&pool, &bootstrap, config.restart_indexing).await?;
        Ok(Self { poll_interval: config.poll_interval(), client, pool })
    }

    pub async fn run(self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.poll_interval);

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                biased;
                _ = stop_receiver.changed() => break,
                _ = timer.tick() => {}
            }

            let storage = self.pool.connection_tagged(MODULE).await?;
            if let Err(err) = self.loop_iteration(storage).await {
                if err.is::<ReplayPending>() {
                    tracing::warn!("{err:#}");
                    continue;
                }
                if err.is::<ReplacedBlock>() {
                    return Err(ViaIndexerDal::retry_displacement(
                        &self.pool, err, self.poll_interval, stop_receiver.changed(),
                    ).await);
                }
                tracing::error!("Failed to process new blocks: {err:#}");
                // A slow failed audit or RPC must not trigger a burst of overdue retries.
                timer.reset();
            }
        }

        tracing::info!("Stop signal received, L1 indexer is shutting down");
        Ok(())
    }

    // Returning the connection flushes a failed transaction's rollback and releases the history lock.
    async fn loop_iteration(&self, mut storage: Connection<'_, Indexer>) -> anyhow::Result<()> {
        let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
        let history = transaction
            .via_indexer_dal()
            .history(MODULE)
            .await?
            .context("Missing history checkpoint during scan")?;
        let saved = match history {
            History::Repair(repair) => return self.repair(transaction, repair).await,
            History::Ready(saved) => saved,
        };
        let height = saved.block.height;
        METRICS.last_indexed_block_number.set(height as usize);
        let scan = match self.check_tip(saved).await? {
            CheckpointStatus::Replaced(block) => Err(block.replaced()),
            CheckpointStatus::Active(start) => {
                let end = start.end_height(0, L1_BLOCKS_CHUNK);
                if end <= height {
                    transaction.commit().await?;
                    return Ok(());
                }
                self.scan_into(&mut transaction, saved, start, end).await
            }
        };
        let last = match scan {
            Ok(next) => next.block.height,
            Err(error) => {
                let Some(ReplacedBlock(block)) = error.downcast_ref() else { return Err(error) };
                ViaIndexerDal::commit_displacement(transaction, MODULE, saved, *block).await?;
                return Err(error.context(ReplayPending));
            }
        };
        transaction.commit().await?;
        METRICS.last_indexed_block_number.set(last as usize);
        tracing::info!("Indexed Bitcoin blocks {} to {last}", height + 1);
        Ok(())
    }

    async fn check_tip(&self, saved: ScanCheckpoint) -> anyhow::Result<CheckpointStatus> {
        let check = self.client.check_history_checkpoint(saved).await;
        METRICS.report_tip(&check);
        check
    }

    async fn scan_into(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        saved: ScanCheckpoint,
        start: ActiveCheckpoint,
        end: u32,
    ) -> anyhow::Result<ScanCheckpoint> {
        let wallets = transaction.via_indexer_dal().wallets_at(saved.block.height).await?;
        let scan = BitcoinInscriptionIndexer::new(self.client.clone(), wallets.into())
            .with_withdrawal_mode(WithdrawalScanMode::Required)
            .scan(start, end, UpgradeScanMode::Ignore)
            .await?;
        let mut effects = transaction.start_transaction().await?;
        let next = message_processors::store_scan(&mut effects, saved, scan).await?;
        self.client.confirm_progress(Some(saved), next, 0).await?;
        effects.commit().await?;
        Ok(next)
    }
}
