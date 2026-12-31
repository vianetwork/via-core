mod message_processors;
mod metrics;
mod startup;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod withdrawal_restart;

use anyhow::{anyhow, ensure, Context};
use metrics::METRICS;
use tokio::sync::watch;
// re-export via_btc_client types
pub use via_btc_client::types::BitcoinNetwork;
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{ActiveCheckpoint, CheckpointStatus, ForkError, ROLLBACK_SEARCH_LIMIT},
    indexer::{BitcoinInscriptionIndexer, UpgradeScanMode, WithdrawalScanMode},
};
use via_indexer_dal::{via_indexer_dal::HISTORY_OWNER, Connection, ConnectionPool, Indexer, IndexerDal};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

const MODULE: &str = "l1_indexer";
const FORK_TOO_DEEP: &str = "Bitcoin fork exceeds the history repair limit. History preserved.";

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 100;

#[derive(Debug)]
pub struct L1Indexer {
    config: ViaBtcWatchConfig,
    bootstrap: ViaBootstrap,
    pool: ConnectionPool<Indexer>,
}

impl L1Indexer {
    pub fn new(
        config: ViaBtcWatchConfig,
        bootstrap: ViaBootstrap,
        pool: ConnectionPool<Indexer>,
    ) -> Self {
        Self { config, bootstrap, pool }
    }

    pub async fn run(self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        // Dropping an open transaction rolls it back, so a stop never waits for Bitcoin or a long rescan.
        tokio::select! {
            biased;
            _ = stop_receiver.wait_for(|stop| *stop) => {}
            result = self.index() => return result,
        }
        tracing::info!("Stop signal received, L1 indexer is shutting down");
        Ok(())
    }

    async fn index(&self) -> anyhow::Result<()> {
        // The first start can walk thousands of headers. Here the health endpoint already answers.
        startup::initialize(&self.pool, &self.bootstrap, self.config.restart_indexing).await?;
        let mut timer = tokio::time::interval(self.config.poll_interval());
        // A slow poll should not queue a burst of idle checks.
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            let storage = self.pool.connection_tagged(MODULE).await?;
            match self.loop_iteration(storage).await {
                Ok(true) => timer.reset_immediately(),
                Ok(false) => {}
                Err(err) => {
                    if let Some(ReplacedBlock(block)) = err.downcast_ref() {
                        tracing::warn!(?block, "Bitcoin replaced a block during the poll. The next poll repairs the history");
                    } else {
                        tracing::error!("Failed to process new blocks: {err:#}");
                    }
                    // A slow failed audit or RPC must not trigger a burst of overdue retries.
                    timer.reset();
                }
            }
        }
    }

    /// Poll again immediately when Bitcoin has more blocks.
    /// Returning the connection flushes a failed transaction's rollback and releases the history lock.
    async fn loop_iteration(&self, mut storage: Connection<'_, Indexer>) -> anyhow::Result<bool> {
        let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
        let old = transaction.via_indexer_dal().read_checkpoint(MODULE).await?;
        let old = old.context("Missing history checkpoint during scan")?;
        METRICS.last_indexed_block_number.set(old.block.height as usize);
        let check = self.bootstrap.client.check_history_checkpoint(old).await;
        METRICS.report_tip(&check);
        let (saved, more) = match check? {
            CheckpointStatus::Active(start) => {
                self.scan(&mut transaction, old, start, L1_BLOCKS_CHUNK).await?
            }
            CheckpointStatus::Replaced(block) => {
                tracing::warn!(?block, "Bitcoin block replaced. Repairing payment history");
                self.repair(&mut transaction, old).await?
            }
        };
        transaction.commit().await?;
        METRICS.last_indexed_block_number.set(saved.block.height as usize);
        if saved != old {
            tracing::info!("Indexed Bitcoin blocks through {}", saved.block.height);
        }
        Ok(more)
    }

    /// Replace everything after the last wallet decision both branches share.
    /// Nothing is visible until the caller commits, so an error leaves the old history in place.
    async fn repair(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        old: ScanCheckpoint,
    ) -> anyhow::Result<(ScanCheckpoint, bool)> {
        let mut dal = transaction.via_indexer_dal();
        dal.check_history(Some(old)).await?;
        let stored = dal.stored_path(old.through(), ROLLBACK_SEARCH_LIMIT).await?;
        let fork = self.bootstrap.client.fork_point(old.through(), &stored).await;
        let fork = fork.map_err(|error| match error {
            ForkError::Source(error) => error.context("Checking active Bitcoin ancestry"),
            ForkError::BeyondLimit => anyhow!(FORK_TOO_DEEP),
            ForkError::MissingHistory => {
                anyhow!("Incomplete stored Bitcoin ancestry. History preserved.")
            }
        })?;
        let mut saved = dal.replay_anchor(fork).await?;
        let mut more = false;
        dal.rewind(MODULE, old, saved).await?;
        let visible = old.block.height;
        while saved.block.height < visible {
            // The tip metric stays NaN here, so a repair that keeps failing still raises the alert.
            let check = self.bootstrap.client.check_history_checkpoint(saved).await?;
            let CheckpointStatus::Active(start) = check else {
                anyhow::bail!("Bitcoin changed branch during the repair. Retry the scan.");
            };
            // The replacement was active at this height, so a lower tip is stale or has changed again.
            let tip = start.tip;
            ensure!(tip >= visible, "Bitcoin tip {tip} is below {visible}. Retry the scan.");
            // An unreadable block above the visible height must not keep replaced payments on display.
            let limit = L1_BLOCKS_CHUNK.min(visible - saved.block.height);
            (saved, more) = self.scan(transaction, saved, start, limit).await?;
        }
        // The old branch can return at any point above. Its rows are still correct, so record no repair.
        ensure!(saved != old, "The replaced Bitcoin block is active again. Retry the scan.");
        // The scan can reach below the fork, where a second fork counts against the same limit.
        let (height, hash, _) = *stored.last().context("Missing stored Bitcoin path")?;
        let lowest = BitcoinBlock { height, hash };
        let kept = transaction.via_indexer_dal().stored_path(lowest, 0).await?;
        ensure!(kept.first() == stored.last(), FORK_TOO_DEEP);
        Ok((saved, more))
    }

    async fn scan(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        saved: ScanCheckpoint,
        start: ActiveCheckpoint,
        limit: u32,
    ) -> anyhow::Result<(ScanCheckpoint, bool)> {
        let tip = start.tip;
        let end = tip.min(saved.block.height.saturating_add(limit));
        if end == saved.block.height {
            return Ok((saved, false));
        }
        let wallets = transaction.via_indexer_dal().wallets_at(saved.block.height).await?;
        let scan = BitcoinInscriptionIndexer::new(self.bootstrap.client.clone(), wallets.into())
            .with_withdrawal_mode(WithdrawalScanMode::Required)
            .scan(start, end, UpgradeScanMode::Ignore)
            .await?;
        let next = message_processors::store_scan(transaction, saved, scan).await?;
        self.bootstrap.client.confirm_progress(Some(saved), next).await?;
        Ok((next, next.block.height < tip))
    }
}
