use anyhow::ensure;
use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    instrument::InstrumentExt,
};

use crate::Indexer;

mod ancestry;
mod coverage;
mod payments;
mod rewind;
pub use ancestry::PaymentCounts;

/// A reset can replace the checkpoint while a scan still holds its old height.
/// Serialize both before the first read, even when there is no checkpoint row yet.
pub const HISTORY_OWNER: TransactionAdvisoryLock =
    TransactionAdvisoryLock::new(AdvisoryLockKey::Pair(1464095563, 1), "history_owner")
        .report_latency();

#[derive(Debug)]
pub struct ViaIndexerDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Indexer>,
}

impl ViaIndexerDal<'_, '_> {
    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "FALSE");

    /// Remove the active history before a bootstrap replaces it. Archives stay.
    /// Hold [`HISTORY_OWNER`] so no scan can commit between the reset and the bootstrap.
    pub async fn reset_history(&mut self) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Resetting history requires a transaction");
        sqlx::query!(
            "WITH blocks AS (DELETE FROM history_blocks),
                  metadata AS (DELETE FROM indexer_metadata),
                  incoming AS (DELETE FROM deposits),
                  outgoing AS (DELETE FROM withdrawals)
             DELETE FROM via_wallets"
        )
        .instrument("reset_history")
        .execute(self.storage)
        .await?;
        Ok(())
    }
}
