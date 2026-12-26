use anyhow::{ensure, Context};
use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    instrument::InstrumentExt,
};
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use crate::{ConnectionPool, Indexer, IndexerDal};

mod ancestry;
mod coverage;
mod payments;
mod publication;
mod repair;
pub use ancestry::PaymentCounts;
pub use publication::Publication;
pub use repair::{History, IncompleteHistory, Repair};

/// A reset can replace the checkpoint while a scan still holds its old height.
/// Serialize both before the first read, even when there is no checkpoint row yet.
pub const HISTORY_OWNER: TransactionAdvisoryLock =
    TransactionAdvisoryLock::new(AdvisoryLockKey::Pair(1464095563, 1), "history_owner")
        .report_latency();

#[derive(Debug)]
pub struct ViaIndexerDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Indexer>,
}

/// Keep the observation that prompted the stop even if Bitcoin switches back during a retry.
#[derive(Debug, Clone, Copy)]
pub enum HistoryStop {
    Replaced(BitcoinBlock),
    Disputed(&'static str),
}

#[derive(Debug, thiserror::Error)]
#[error("Bitcoin history stop unconfirmed. Reconcile before restart.")]
struct PendingStop {
    module: &'static str,
    saved: ScanCheckpoint,
    cause: HistoryStop,
}

impl HistoryStop {
    pub async fn commit(
        self,
        mut owner: Connection<'_, Indexer>,
        module: &'static str,
        saved: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        let result = async {
            let mut dal = owner.via_indexer_dal();
            dal.use_visible().await?;
            let (current, stopped) =
                dal.checkpoint_state(module).await?.context("Missing history checkpoint")?;
            ensure!(current == saved, "Changed history checkpoint for {module}");
            // A lost commit reply or another reader can leave a matching stop in place.
            let plan = if !stopped {
                Some(dal.pause_history(module, None).await?)
            } else if matches!(self, Self::Disputed(_)) {
                let (repair, conflict) = dal.pending_repair(module, current).await?;
                conflict.is_none().then_some(repair.id)
            } else {
                None
            };
            if let (Self::Disputed(reason), Some(id)) = (self, plan) {
                dal.dispute(id, reason).await?;
            }
            owner.commit().await?;
            anyhow::Ok(())
        }
        .await;
        match self {
            Self::Replaced(block) => result.context(ReplacedBlock(block)),
            Self::Disputed(reason) => result.context(IncompleteHistory(reason)),
        }
        .context(PendingStop { module, saved, cause: self })
    }

    /// Release the first connection before retrying, including with a single-connection pool.
    pub async fn retry(
        pool: &ConnectionPool<Indexer>,
        error: anyhow::Error,
        period: std::time::Duration,
        shutdown: impl std::future::Future,
    ) -> anyhow::Error {
        let Some(pending) = error.downcast_ref::<PendingStop>() else { return error };
        let save = || async {
            let mut storage = pool.connection_tagged("via_btc_recovery").await?;
            let owner = HISTORY_OWNER.begin(&mut storage).await?;
            pending.cause.commit(owner, pending.module, pending.saved).await
        };
        if !zksync_db_connection::via_btc::retry_marker(period, shutdown, save).await {
            return error;
        }
        match pending.cause {
            Self::Replaced(block) => block.replaced(),
            Self::Disputed(reason) => IncompleteHistory(reason).into(),
        }
    }
}

impl ViaIndexerDal<'_, '_> {
    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "stopped");

    // A pooled session can put the replay tables first, even before a fresh start or a retry.
    async fn use_visible(&mut self) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Visible history requires a history transaction");
        sqlx::query("SET LOCAL search_path TO pg_catalog, public, pg_temp")
            .instrument("use_visible_history")
            .execute(self.storage)
            .await?;
        Ok(())
    }

    /// Remove the active history before a bootstrap replaces it.
    /// Published archives stay.
    /// Hold [`HISTORY_OWNER`] so no repair can begin between the check and the write.
    pub async fn reset_history(&mut self) -> anyhow::Result<()> {
        self.use_visible().await?;
        self.ensure_no_repair().await?;
        sqlx::query!(
            "WITH blocks AS (DELETE FROM history_blocks),
                  metadata AS (DELETE FROM indexer_metadata),
                  incoming AS (DELETE FROM deposits WHERE block_number >= 0),
                  outgoing AS (DELETE FROM withdrawals WHERE block_number >= 0)
             DELETE FROM via_wallets"
        )
        .instrument("reset_history")
        .execute(self.storage)
        .await?;
        Ok(())
    }
}
