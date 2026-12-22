use std::sync::Arc;

use anyhow::Context;
use via_btc_client::{bootstrap::ViaBootstrap, client::BitcoinClient};
use via_indexer_dal::{Indexer, IndexerDal};
use zksync_config::configs::via_consensus::ViaGenesisConfig;
use zksync_dal::ConnectionPool;
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails};

#[derive(Debug)]
pub struct ViaIndexerStorageInitializer {
    pool: ConnectionPool<Indexer>,
    bootstrap: ViaBootstrap,
    module: &'static str,
    restart_indexing: bool,
}

impl ViaIndexerStorageInitializer {
    pub fn new(
        pool: ConnectionPool<Indexer>,
        client: Arc<BitcoinClient>,
        config: ViaGenesisConfig,
        module: &'static str,
        restart_indexing: bool,
    ) -> Self {
        let bootstrap = ViaBootstrap::new(client, config);

        Self { pool, bootstrap, module, restart_indexing }
    }

    /// Returns the wallets valid after the indexer checkpoint.
    /// An undated wallet blocks resume and automatic reset. Only `restart_indexing` overrides it.
    /// Scanning then resumes at the block after the bootstrap block, where bootstrap wallets apply.
    pub async fn indexer_wallets(&self) -> anyhow::Result<SystemWallets> {
        let mut storage = self.pool.connection().await?;
        let mut transaction = storage.start_transaction().await?;
        // A legacy reader could save a rotation ahead of its checkpoint. Height zero hides that gap.
        if !self.restart_indexing
            && transaction.via_wallet_dal().get_system_wallets_raw(0).await?.is_some()
        {
            anyhow::bail!(
                "Undated wallet in via_wallets. History preserved. Enabling restart_indexing deletes history."
            );
        }
        let checkpoint =
            transaction.via_indexer_dal().get_last_processed_l1_block(self.module).await?;

        if checkpoint != 0 && !self.restart_indexing {
            let wallets = transaction
                .via_wallet_dal()
                .get_system_wallets_raw(checkpoint as i64)
                .await?
                .context("Indexer wallets are missing")?;
            return SystemWallets::try_from(wallets);
        }

        let state = self.bootstrap.process_bootstrap_messages().await?;
        let start = state.starting_block_number;
        transaction.via_transactions_dal().delete_transactions(0).await?;
        transaction.via_indexer_dal().delete_metadata().await?;
        transaction.via_wallet_dal().delete_wallets().await?;
        transaction
            .via_wallet_dal()
            .insert_wallets(&SystemWalletsDetails::try_from(&state)?, start.into())
            .await?;
        transaction.via_indexer_dal().init_indexer_metadata(self.module, start).await?;
        transaction.commit().await?;

        tracing::info!("Indexer replays the blocks after bootstrap block {start}");
        Ok(state.wallets)
    }
}
