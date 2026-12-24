use std::sync::Arc;

use anyhow::{ensure, Context};
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{BitcoinClient, CheckpointStatus},
};
use via_indexer_dal::{
    via_indexer_dal::{History, IncompleteHistory, PaymentCounts, Repair, HISTORY_OWNER},
    Connection, Indexer, IndexerDal,
};
use zksync_config::configs::via_consensus::ViaGenesisConfig;
use zksync_dal::ConnectionPool;
use zksync_types::{btc_block::ScanCheckpoint, via_wallet::SystemWallets};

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

    /// A pending repair can start only the history task. Its first poll resumes the separate copy.
    pub async fn indexer_wallets(&self) -> anyhow::Result<SystemWallets> {
        let mut storage = self.pool.connection().await?;
        let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
        if self.restart_indexing {
            let wallets = self.bootstrap_history(&mut transaction, None).await?;
            transaction.commit().await?;
            return Ok(wallets);
        }

        // Height zero hides the order of historical wallet changes.
        ensure!(
            transaction.via_indexer_dal().get_system_wallets_raw(0).await?.is_none(),
            "Undated wallet in via_wallets. History preserved. Enabling restart_indexing deletes history."
        );
        let mut dal = transaction.via_indexer_dal();
        let state = dal.history(self.module).await?;
        let wallets = match state {
            None => {
                dal.rebuild_target(None).await?;
                self.bootstrap_history(&mut transaction, None).await?
            }
            Some(History::Ready(saved)) => {
                let target = match dal.rebuild_target(Some(saved)).await {
                    Err(error) if error.is::<IncompleteHistory>() => {
                        let id = dal.pause_history(self.module, None).await?;
                        dal.dispute(id, &error.to_string()).await?;
                        transaction.commit().await?;
                        return Err(error);
                    }
                    result => result?,
                };
                if let Some(target) = target {
                    dal.pause_history(self.module, Some(target)).await?;
                    transaction.commit().await?;
                    // A failed bootstrap read must leave the visible history behind a durable stop.
                    transaction = HISTORY_OWNER.begin(&mut storage).await?;
                    let Some(History::Repair(repair)) =
                        transaction.via_indexer_dal().history(self.module).await?
                    else {
                        anyhow::bail!("History changed before starting a separate rebuild");
                    };
                    self.resume(&mut transaction, repair).await?
                } else {
                    if let CheckpointStatus::Replaced(block) =
                        self.bootstrap.client.check_checkpoint(saved).await?
                    {
                        dal.pause_history(self.module, None).await?;
                        tracing::warn!(
                            ?block,
                            "Saved Bitcoin block replaced, scheduling history repair"
                        );
                    }
                    dal.wallets_at(saved.block.height).await?
                }
            }
            Some(History::Repair(repair)) => self.resume(&mut transaction, repair).await?,
        };
        transaction.commit().await?;
        Ok(wallets)
    }

    async fn resume(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        repair: Repair,
    ) -> anyhow::Result<SystemWallets> {
        let mut dal = transaction.via_indexer_dal();
        if let Some(first) = repair.replay_from {
            let position = dal.replay_position(self.module).await?;
            dal.use_rebuild().await?;
            if repair.rebuild {
                let (state, start) = self.bootstrap.process_bootstrap_messages().await?;
                ensure!(
                    first == state.starting_block_number,
                    "History rebuild bootstrap height changed"
                );
                dal.check_position(start).await?;
                ensure!(
                    dal.wallets_at(first).await? == state.wallets,
                    "History rebuild bootstrap wallets changed"
                );
            }
            return dal.wallets_at(position.block.height).await;
        }
        if repair.rebuild {
            return self.bootstrap_history(transaction, Some(&repair)).await;
        }
        ensure!(
            matches!(self.bootstrap.client.check_checkpoint(repair.original).await?, CheckpointStatus::Replaced(_)),
            "Bitcoin history stopped after a replaced block. The original branch returned. Preserve history and reconcile."
        );
        dal.wallets_at(repair.original.block.height).await
    }

    async fn bootstrap_history(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        repair: Option<&Repair>,
    ) -> anyhow::Result<SystemWallets> {
        let (state, checkpoint) = self.bootstrap.process_bootstrap_messages().await?;
        let start = state.starting_block_number;
        if let Some(repair) = repair {
            ensure!(
                start <= repair.original.block.height,
                "Bootstrap is ahead of the restored Bitcoin position"
            );
            let mut dal = transaction.via_indexer_dal();
            dal.reserve_replay(repair.id, start).await?;
            dal.use_rebuild().await?;
        }
        let CheckpointStatus::Active(active) =
            self.bootstrap.client.check_checkpoint(checkpoint).await?
        else {
            anyhow::bail!("Bitcoin bootstrap changed before history initialization");
        };
        let path = active.opening_path()?;
        let (parent, blocks) = path.split_first().context("Missing bootstrap ancestry")?;
        if self.restart_indexing {
            tracing::warn!(
                start,
                "Explicit history reset requested. Replacing indexed payments and wallets"
            );
            transaction.via_indexer_dal().reset_blocks().await?;
            transaction.via_indexer_dal().delete_metadata().await?;
            transaction.via_transactions_dal().delete_transactions(0).await?;
            transaction.via_indexer_dal().delete_wallets().await?;
        }
        let mut dal = transaction.via_indexer_dal();
        dal.init_from_bootstrap(self.module, &state, checkpoint).await?;
        dal.record_path(
            ScanCheckpoint::at(parent.height, parent.hash),
            checkpoint,
            blocks,
            &[PaymentCounts::default()],
        )
        .await?;
        self.bootstrap.client.confirm_checkpoint(checkpoint).await?;
        tracing::info!("Indexer replays the blocks after bootstrap block {start}");
        Ok(state.wallets)
    }
}
