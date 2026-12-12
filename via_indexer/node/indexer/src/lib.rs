mod message_processors;
mod metrics;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod withdrawal_restart;

use std::sync::Arc;

use message_processors::WithdrawalProcessor;
use anyhow::Context;
use metrics::METRICS;
use tokio::sync::watch;
// re-export via_btc_client types
pub use via_btc_client::types::BitcoinNetwork;
use via_btc_client::{
    client::BitcoinClient,
    indexer::{BitcoinInscriptionIndexer, WithdrawalScanMode},
};
use via_indexer_dal::{Connection, ConnectionPool, Indexer, IndexerDal};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::via_wallet::SystemWallets;

use self::message_processors::MessageProcessor;
use crate::message_processors::{L1ToL2MessageProcessor, SystemWalletProcessor};

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 100;

#[derive(Debug)]
pub struct L1Indexer {
    config: ViaBtcWatchConfig,
    indexer: BitcoinInscriptionIndexer,
    pool: ConnectionPool<Indexer>,
    system_wallet_processor: SystemWalletProcessor,
    message_processors: Vec<Box<dyn MessageProcessor>>,
}

impl L1Indexer {
    pub async fn new(
        config: ViaBtcWatchConfig,
        indexer: BitcoinInscriptionIndexer,
        client: Arc<BitcoinClient>,
        pool: ConnectionPool<Indexer>,
    ) -> anyhow::Result<Self> {
        let system_wallet_processor = SystemWalletProcessor::new(client.clone());

        let message_processors: Vec<Box<dyn MessageProcessor>> = vec![
            Box::new(L1ToL2MessageProcessor::new(client.clone())),
            Box::new(WithdrawalProcessor::new(client)),
        ];

        Ok(Self {
            config,
            indexer: indexer.with_withdrawal_mode(WithdrawalScanMode::Required),
            pool,
            system_wallet_processor,
            message_processors,
        })
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.config.poll_interval());
        let pool = self.pool.clone();

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = pool.connection_tagged(L1Indexer::module_name()).await?;
            match self.loop_iteration(&mut storage).await {
                Ok(()) => { /* everything went fine */ }
                Err(err) => {
                    tracing::error!("Failed to process new blocks: {err}");
                }
            }
        }

        tracing::info!("Stop signal received, via_btc_watch is shutting down");
        Ok(())
    }

    // Adapted from main node BtcWatch::process_scan, but scans block by block and stops at first rotation:
    // chunk-wide rotation writes would use stale wallets.
    // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/node/via_btc_watch/src/lib.rs#L101-L196
    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Indexer>,
    ) -> anyhow::Result<()> {
        let mut transaction = storage.start_transaction().await?;
        let last_processed_bitcoin_block = transaction
            .via_indexer_dal()
            .get_last_processed_l1_block(L1Indexer::module_name())
            .await? as u32;

        let current_l1_block_number = self.indexer.fetch_block_height().await? as u32;
        // Set both before scan: deferred scan shows as lag, restart does not.
        METRICS.current_block_number.set(current_l1_block_number as usize);
        METRICS.last_indexed_block_number.set(last_processed_bitcoin_block as usize);
        if current_l1_block_number <= last_processed_bitcoin_block {
            return Ok(());
        }
        let to_block = current_l1_block_number.min(last_processed_bitcoin_block + L1_BLOCKS_CHUNK);

        let wallets = transaction
            .via_wallet_dal()
            .get_system_wallets_raw(last_processed_bitcoin_block.into())
            .await?
            .context("Indexer wallets are missing")?;
        let wallets = SystemWallets::try_from(wallets)?;
        self.indexer.update_system_wallets(
            Some(wallets.sequencer),
            Some(wallets.bridge),
            Some(wallets.verifiers),
            Some(wallets.governance),
        );
        // Scanner authorizes with block-opening wallets: processor compares with copy it updates.
        let mut wallets = SystemWallets::clone(&self.indexer.get_state());

        // Rotation in block H applies from H+1: batch ends at H.
        let mut messages = Vec::new();
        let mut last_block = last_processed_bitcoin_block;
        while last_block < to_block {
            last_block += 1;
            let block_messages = self.indexer.process_block(last_block).await?;
            let rotated = self
                .system_wallet_processor
                .process_block(&mut transaction, &block_messages, &mut wallets)
                .await?;
            messages.extend(block_messages);
            if rotated {
                break;
            }
        }

        for processor in self.message_processors.iter_mut() {
            processor
                .process_messages(&mut transaction, messages.clone(), &mut self.indexer)
                .await?;
        }

        transaction
            .via_indexer_dal()
            .update_last_processed_l1_block(L1Indexer::module_name(), last_block)
            .await?;
        transaction.commit().await?;

        METRICS.last_indexed_block_number.set(last_block as usize);

        tracing::info!(
            "Blocks from {} to {} processed",
            last_processed_bitcoin_block,
            last_block
        );

        Ok(())
    }

    pub fn module_name() -> &'static str {
        "l1_indexer"
    }
}
