use std::sync::Arc;

use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{BitcoinClient, CheckpointStatus},
};
use via_indexer_dal::{
    via_indexer_dal::{ViaIndexerDal, HISTORY_OWNER},
    Indexer, IndexerDal,
};
use zksync_config::configs::via_consensus::ViaGenesisConfig;
use zksync_dal::ConnectionPool;
use zksync_types::via_wallet::SystemWallets;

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
                transaction.via_indexer_dal().get_system_wallets_raw(0).await?.is_none(),
                "Undated wallet in via_wallets. History preserved. Enabling restart_indexing deletes history."
            );
            if let Some(saved) =
                transaction.via_indexer_dal().history_checkpoint(self.module).await?
            {
                if let CheckpointStatus::Replaced(block) =
                    self.bootstrap.client.check_checkpoint(saved).await?
                {
                    if let Err(err) =
                        ViaIndexerDal::commit_displacement(transaction, self.module, saved, block)
                            .await
                    {
                        drop(storage);
                        tracing::error!(
                            "Retrying Bitcoin history stop before startup exits: {err:#}"
                        );
                        return Err(ViaIndexerDal::retry_displacement(
                            &self.pool,
                            err,
                            std::time::Duration::from_secs(5),
                            std::future::pending::<()>(),
                        )
                        .await);
                    }
                    return Err(block.replaced());
                }
                let wallets = transaction.via_indexer_dal().wallets_at(saved.block.height).await?;
                transaction.commit().await?;
                return Ok(wallets);
            }
        }

        let (state, checkpoint) = self.bootstrap.process_bootstrap_messages().await?;
        let start = state.starting_block_number;
        if self.restart_indexing {
            tracing::warn!(
                start,
                "Explicit history reset requested. Replacing indexed payments and wallets"
            );
            transaction.via_indexer_dal().delete_metadata().await?;
            transaction.via_transactions_dal().delete_transactions(0).await?;
            transaction.via_indexer_dal().delete_wallets().await?;
        }
        transaction.via_indexer_dal().init_from_bootstrap(self.module, &state, checkpoint).await?;
        self.bootstrap.client.confirm_checkpoint(checkpoint).await?;
        transaction.commit().await?;

        tracing::info!("Indexer replays the blocks after bootstrap block {start}");
        Ok(state.wallets)
    }
}
