use std::sync::Arc;

use anyhow::{ensure, Context};
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{BitcoinClient, CheckpointStatus},
};
use via_indexer_dal::{
    via_indexer_dal::{
        History, IncompleteHistory, PaymentCounts, Repair, ViaIndexerDal, HISTORY_OWNER,
    },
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

        let mut dal = transaction.via_indexer_dal();
        let state = dal.history(self.module).await?;
        let wallets = match state {
            None => {
                dal.rebuild_target(None).await?;
                self.bootstrap_history(&mut transaction, None).await?
            }
            Some(History::Ready(saved)) => {
                if let Some(wallets) = self.open_saved(transaction, saved).await? {
                    return Ok(wallets);
                }
                transaction = HISTORY_OWNER.begin(&mut storage).await?;
                let Some(History::Repair(repair)) =
                    transaction.via_indexer_dal().history(self.module).await?
                else {
                    anyhow::bail!("History changed before starting repair");
                };
                self.resume(&mut transaction, repair).await?
            }
            Some(History::Repair(repair)) => self.resume(&mut transaction, repair).await?,
        };
        transaction.commit().await?;
        Ok(wallets)
    }

    /// Return wallets for ordinary scanning or commit a stop before opening the repair.
    async fn open_saved(
        &self,
        mut transaction: Connection<'_, Indexer>,
        saved: ScanCheckpoint,
    ) -> anyhow::Result<Option<SystemWallets>> {
        let status = self.bootstrap.client.check_checkpoint(saved).await;
        // A confirmed replacement must survive even if the wallets cannot be read.
        if let Ok(CheckpointStatus::Replaced(block)) = status {
            tracing::warn!(?block, "Bitcoin block replaced. Scheduling repair");
            ViaIndexerDal::commit_displacement(transaction, self.module, block).await?;
            return Ok(None);
        }

        let mut dal = transaction.via_indexer_dal();
        let audit = async {
            let target = dal.rebuild_target(Some(saved)).await?;
            if target.is_none() {
                status?;
                // The bootstrap can move after the saved tip was checked.
                self.check_bootstrap(&mut dal, None).await?;
            }
            anyhow::Ok(target)
        };
        let wallets = match audit.await {
            Ok(None) => Some(dal.wallets_at(saved.block.height).await?),
            Ok(target) => {
                dal.pause_history(self.module, target).await?;
                None
            }
            Err(error) if error.is::<IncompleteHistory>() => {
                let stop = async {
                    let mut dal = transaction.via_indexer_dal();
                    let id = dal.pause_history(self.module, None).await?;
                    dal.dispute(id, &error.to_string()).await?;
                    transaction.commit().await?;
                    anyhow::Ok(())
                };
                stop.await
                    .with_context(|| format!("Bitcoin history stop unconfirmed after {error:#}"))?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        transaction.commit().await?;
        Ok(wallets)
    }

    async fn check_bootstrap(
        &self,
        dal: &mut ViaIndexerDal<'_, '_>,
        replay_from: Option<u32>,
    ) -> anyhow::Result<()> {
        // Bitcoin looks up the configured txid, but wallet rows use the normalized ID without input scripts.
        let (state, start) = self.bootstrap.process_bootstrap_messages().await?;
        if let Some(first) = replay_from {
            ensure!(
                first == state.starting_block_number,
                "History rebuild bootstrap height changed"
            );
        }
        // A different configured transaction alone is not evidence that the stored branch changed.
        dal.check_bootstrap(&state.bootstrap_tx_id.to_string()).await?;
        dal.check_position(start).await?;
        ensure!(
            dal.wallets_at(state.starting_block_number).await? == state.wallets,
            "History bootstrap wallets changed"
        );
        Ok(())
    }

    async fn resume(
        &self,
        transaction: &mut Connection<'_, Indexer>,
        repair: Repair,
    ) -> anyhow::Result<SystemWallets> {
        let mut dal = transaction.via_indexer_dal();
        if !repair.rebuild {
            dal.check_original(&repair).await?;
            self.check_bootstrap(&mut dal, None).await?;
        }
        if let Some(first) = repair.replay_from {
            let position = dal.replay_position(&repair).await?;
            dal.check_replay(&repair, position).await?;
            dal.use_rebuild().await?;
            if repair.rebuild {
                self.check_bootstrap(&mut dal, Some(first)).await?;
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
        if let Some(repair) = repair {
            dal.bind_replay(repair.id).await?;
        }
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
