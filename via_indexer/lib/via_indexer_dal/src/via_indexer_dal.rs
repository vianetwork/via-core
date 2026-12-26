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

#[derive(Debug, thiserror::Error)]
#[error("Bitcoin history stop unconfirmed. Reconcile before restart.")]
struct PendingStop {
    module: &'static str,
    saved: ScanCheckpoint,
}

impl ViaIndexerDal<'_, '_> {
    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "stopped");

    pub async fn commit_displacement(
        mut owner: Connection<'_, Indexer>,
        module: &'static str,
        saved: ScanCheckpoint,
        block: BitcoinBlock,
    ) -> anyhow::Result<()> {
        async {
            // The history lock covers both reads and writes, including retries after a lost commit reply.
            let mut dal = owner.via_indexer_dal();
            let (current, stopped) =
                dal.checkpoint_state(module).await?.context("Missing history checkpoint")?;
            ensure!(current == saved, "Changed history checkpoint for {module}");
            if !stopped {
                dal.pause_history(module, None).await?;
            }
            owner.commit().await?;
            anyhow::Ok(())
        }
        .await
        .context(ReplacedBlock(block))
        .context(PendingStop { module, saved })
    }

    pub async fn retry_displacement(
        pool: &ConnectionPool<Indexer>,
        error: anyhow::Error,
        period: std::time::Duration,
        shutdown: impl std::future::Future,
    ) -> anyhow::Error {
        let (Some(pending), Some(&ReplacedBlock(block))) =
            (error.downcast_ref::<PendingStop>(), error.downcast_ref())
        else {
            return error;
        };
        let save = || async {
            let mut storage = pool.connection_tagged("via_btc_recovery").await?;
            let owner = HISTORY_OWNER.begin(&mut storage).await?;
            Self::commit_displacement(owner, pending.module, pending.saved, block).await
        };
        if zksync_db_connection::via_btc::retry_marker(period, shutdown, save).await {
            return block.replaced();
        }
        error
    }

    /// Remove the active history before a bootstrap replaces it.
    /// Published archives stay.
    /// Hold [`HISTORY_OWNER`] so no repair can begin between the check and the write.
    pub async fn reset_history(&mut self) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Resetting history requires the history lock");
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
