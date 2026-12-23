use std::sync::Arc;

use anyhow::Context;
use via_btc_client::{bootstrap::ViaBootstrap, client::BitcoinClient};
use via_indexer_dal::{via_indexer_dal::HISTORY_OWNER, Indexer, IndexerDal};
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
    /// Only an explicit reset may replace existing history.
    pub async fn indexer_wallets(&self) -> anyhow::Result<SystemWallets> {
        let mut storage = self.pool.connection().await?;
        let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
        if !self.restart_indexing {
            // A legacy reader could save a rotation ahead of its checkpoint. Height zero hides that gap.
            anyhow::ensure!(
                transaction.via_wallet_dal().get_system_wallets_raw(0).await?.is_none(),
                "Undated wallet in via_wallets. History preserved. Enabling restart_indexing deletes history."
            );
            if let Some(height) =
                transaction.via_indexer_dal().get_last_processed_l1_block(self.module).await?
            {
                let wallets = transaction
                    .via_wallet_dal()
                    .get_system_wallets_raw(height.into())
                    .await?
                    .context("Indexer wallets are missing")?;
                return SystemWallets::try_from(wallets);
            }
        }

        let state = self.bootstrap.process_bootstrap_messages().await?;
        let start = state.starting_block_number;
        if self.restart_indexing {
            tracing::warn!(
                start,
                "Explicit history reset requested. Replacing indexed payments and wallets"
            );
            transaction.via_indexer_dal().delete_metadata().await?;
            transaction.via_transactions_dal().delete_transactions(0).await?;
            transaction.via_wallet_dal().delete_wallets().await?;
        }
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
