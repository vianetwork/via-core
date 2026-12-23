mod message_processors;
mod metrics;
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
    client::BitcoinClient,
    indexer::{BitcoinInscriptionIndexer, WithdrawalScanMode},
};
use via_indexer_dal::{via_indexer_dal::HISTORY_OWNER, Connection, ConnectionPool, Indexer, IndexerDal};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::via_wallet::SystemWallets;

use self::message_processors::{
    L1ToL2MessageProcessor, MessageProcessor, SystemWalletProcessor, WithdrawalProcessor,
};

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 100;

#[derive(Debug)]
pub struct L1Indexer {
    poll_interval: Duration,
    indexer: BitcoinInscriptionIndexer,
    pool: ConnectionPool<Indexer>,
    system_wallet_processor: SystemWalletProcessor,
    message_processors: Vec<Box<dyn MessageProcessor>>,
}

impl L1Indexer {
    pub fn new(
        config: ViaBtcWatchConfig,
        indexer: BitcoinInscriptionIndexer,
        client: Arc<BitcoinClient>,
        pool: ConnectionPool<Indexer>,
    ) -> Self {
        Self {
            poll_interval: config.poll_interval(),
            indexer: indexer.with_withdrawal_mode(WithdrawalScanMode::Required),
            pool,
            system_wallet_processor: SystemWalletProcessor::new(client.clone()),
            message_processors: vec![
                Box::new(L1ToL2MessageProcessor::new(client.clone())),
                Box::new(WithdrawalProcessor::new(client)),
            ],
        }
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.poll_interval);

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = self.pool.connection_tagged(Self::module_name()).await?;
            if let Err(err) = self.loop_iteration(&mut storage).await {
                tracing::error!("Failed to process new blocks: {err:#}");
            }
        }

        tracing::info!("Stop signal received, L1 indexer is shutting down");
        Ok(())
    }

    // Scanning past a wallet change would authorize the next block with stale wallets.
    // History follows the tip under its own lock, without the node's reorg checks or height cap.
    // Adapted from main node BtcWatch (stop at the first rotation instead of rescanning).
    // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/node/via_btc_watch/src/lib.rs#L93-L196
    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Indexer>,
    ) -> anyhow::Result<()> {
        let mut transaction = HISTORY_OWNER.begin(storage).await?;
        let last_processed_bitcoin_block = transaction
            .via_indexer_dal()
            .get_last_processed_l1_block(L1Indexer::module_name())
            .await?
            .context("Missing history checkpoint during scan")?;

        let current_l1_block_number = u32::try_from(self.indexer.fetch_block_height().await?)
            .context("Invalid Bitcoin tip height")?;
        // Report lag even if a read fails or the reader restarts at the tip.
        METRICS.current_block_number.set(current_l1_block_number as usize);
        METRICS.last_indexed_block_number.set(last_processed_bitcoin_block as usize);
        if current_l1_block_number <= last_processed_bitcoin_block {
            return Ok(());
        }
        let to_block = current_l1_block_number
            .min(last_processed_bitcoin_block.saturating_add(L1_BLOCKS_CHUNK));

        let rows = transaction
            .via_wallet_dal()
            .get_system_wallets_raw(last_processed_bitcoin_block.into())
            .await?
            .context("Indexer wallets are missing")?;
        self.indexer.update_system_wallets(SystemWallets::try_from(rows)?);
        let mut pending_wallets = self.indexer.get_state();

        let mut messages = Vec::new();
        let mut last_block = last_processed_bitcoin_block;
        while last_block < to_block {
            last_block += 1;
            let block_messages = self
                .indexer
                .process_block(last_block)
                .await
                .with_context(|| format!("Failed to scan Bitcoin block {last_block}"))?;
            let rotated = self
                .system_wallet_processor
                .process_block(&mut transaction, &block_messages, &mut pending_wallets)
                .await?;
            messages.extend(block_messages);
            if rotated {
                break;
            }
        }

        for processor in &self.message_processors {
            processor.process_messages(&mut transaction, &messages).await?;
        }

        transaction
            .via_indexer_dal()
            .update_last_processed_l1_block(L1Indexer::module_name(), last_block)
            .await?;
        transaction.commit().await?;

        METRICS.last_indexed_block_number.set(last_block as usize);

        tracing::info!(
            "Blocks from {} to {} processed",
            last_processed_bitcoin_block + 1,
            last_block
        );

        Ok(())
    }

    pub fn module_name() -> &'static str {
        "l1_indexer"
    }
}
