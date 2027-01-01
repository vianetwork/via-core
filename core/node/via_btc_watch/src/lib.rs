mod message_processors;
mod metrics;

use anyhow::Context;
use tokio::sync::watch;
use via_btc_client::{
    client::{CheckpointStatus, HEAD_MAX_AGE},
    indexer::{BitcoinInscriptionIndexer, UpgradeScanMode, WithdrawalScanMode},
    traits::BitcoinOps,
};
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock};
use zksync_config::{configs::via_btc_watch::L1_BLOCKS_CHUNK, ViaBtcWatchConfig};
use zksync_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Core, CoreDal,
};

#[cfg(test)]
mod test;

use crate::metrics::METRICS;

#[derive(Debug)]
pub struct BtcWatch {
    btc_watch_config: ViaBtcWatchConfig,
    indexer: BitcoinInscriptionIndexer,
    pool: ConnectionPool<Core>,
    upgrades: UpgradeScanMode,
    // A replacement that the database has not accepted yet.
    unsaved_stop: Option<BitcoinBlock>,
}

impl BtcWatch {
    pub async fn new(
        btc_watch_config: ViaBtcWatchConfig,
        indexer: BitcoinInscriptionIndexer,
        pool: ConnectionPool<Core>,
        is_main_node: bool,
    ) -> anyhow::Result<Self> {
        if is_main_node {
            let mut storage = pool.connection_tagged(BtcWatch::module_name()).await?;

            storage
                .protocol_versions_dal()
                .latest_semantic_version()
                .await
                .context("Failed to load the latest protocol semantic version")?
                .context("Protocol version is missing")?;
        }

        Ok(Self {
            btc_watch_config,
            indexer: indexer.with_withdrawal_mode(WithdrawalScanMode::Ignore),
            pool,
            upgrades: if is_main_node { UpgradeScanMode::Required } else { UpgradeScanMode::Ignore },
            unsaved_stop: None,
        })
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.btc_watch_config.poll_interval());
        let pool = self.pool.clone();

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = pool.connection_tagged(BtcWatch::module_name()).await?;
            match self.loop_iteration(&mut storage).await {
                Ok(()) => { /* everything went fine */ }
                Err(err) => {
                    METRICS.errors.inc();
                    tracing::error!("Failed to process new blocks: {err:#}");
                }
            }
        }

        tracing::info!("Stop signal received, via_btc_watch is shutting down");
        Ok(())
    }

    async fn loop_iteration(&mut self, storage: &mut Connection<'_, Core>) -> anyhow::Result<()> {
        let mut tx = BTC_WATCH_OWNER.begin(storage).await?;
        let stopped = tx.via_indexer_dal().stopped_at().await?;
        METRICS.stopped_at.set(stopped);
        if stopped > 0 {
            return tx.commit().await.map_err(Into::into);
        }
        if let Some(block) = self.unsaved_stop {
            return self.stop(tx, block).await;
        }
        let saved = tx.via_indexer_dal().watch_checkpoint().await?;
        let client = self.indexer.client().clone();
        let head = client.head(HEAD_MAX_AGE).await?;
        METRICS.settled_block.set(head.settled().height.into());
        if head.is_at(saved) {
            return tx.commit().await.map_err(Into::into);
        }
        let start = match client.check_checkpoint(saved).await? {
            CheckpointStatus::Active(start) => start,
            CheckpointStatus::Replaced(block) => return self.stop(tx, block).await,
        };
        let height = saved.block.height;
        let end = head.settled().height.min(height.saturating_add(L1_BLOCKS_CHUNK));
        if end <= height {
            return tx.commit().await.map_err(Into::into);
        }
        let wallets = tx.via_indexer_dal().wallets_at(height).await?;
        self.indexer.update_system_wallets(wallets);
        let mut owner = tx;
        let mut progress = metrics::ScanProgress::new();
        let staged: anyhow::Result<_> = async {
            let mut scan = self.indexer.scan(start, end, self.upgrades).await?;
            let mut tx = owner.start_transaction().await?;
            let deposits = message_processors::enqueue_deposits(&mut tx, &scan.messages).await?;
            message_processors::process_votes(
                &mut tx,
                &scan.messages,
                &mut self.indexer,
                &mut progress,
            )
            .await?;
            message_processors::process_upgrades(
                &mut tx,
                std::mem::take(&mut scan.upgrades),
                &mut progress,
            )
            .await?;

            tx.via_indexer_dal()
                .advance_watch(scan.checkpoint, &scan.verified, &scan.wallets)
                .await?;
            client.confirm_scan(saved, scan.checkpoint).await?;
            tx.commit().await?;
            Ok((scan, deposits))
        }
        .await;
        if let Some(ReplacedBlock(block)) = staged.as_ref().err().and_then(|err| err.downcast_ref())
        {
            return self.stop(owner, *block).await;
        }
        owner.commit().await?;
        let (scan, deposits) = staged?;
        for (stage, value) in progress {
            METRICS.inscriptions_processed[&stage].set(value);
        }
        let last = scan.checkpoint.block;
        METRICS.deposit.inc_by(deposits);
        for wallet in scan.changed_wallets() {
            METRICS.system_wallets[&wallet].inc();
        }
        tracing::info!("The btc_watch processed blocks from {} to {}", height + 1, last.height);
        Ok(())
    }

    async fn stop(
        &mut self,
        owner: Connection<'_, Core>,
        block: BitcoinBlock,
    ) -> anyhow::Result<()> {
        ViaIndexerDal::commit_displacement(owner, block, &mut self.unsaved_stop).await?;
        METRICS.stopped_at.set(block.height.into());
        Err(block.replaced())
    }

    fn module_name() -> &'static str {
        "via_btc_watch"
    }
}
