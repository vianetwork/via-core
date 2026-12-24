use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::InstrumentExt,
};

use crate::Indexer;

mod ancestry;
mod publication;
mod repair;
pub use ancestry::PaymentCounts;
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

impl ViaIndexerDal<'_, '_> {
    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "stopped");

    pub async fn reset_blocks(&mut self) -> anyhow::Result<()> {
        let result = sqlx::query!("SELECT id FROM history_repairs WHERE published_at IS NULL")
            .instrument("check_pending_repair")
            .fetch_optional(self.storage)
            .await?;
        anyhow::ensure!(result.is_none(), "History repair is pending. Preserve both copies.");
        sqlx::query!("DELETE FROM history_blocks")
            .instrument("reset_history_blocks")
            .execute(self.storage)
            .await?;
        Ok(())
    }

    pub async fn delete_metadata(&mut self) -> DalResult<()> {
        sqlx::query!(
            r#"
            DELETE FROM indexer_metadata
            "#,
        )
        .instrument("delete_metadata")
        .execute(self.storage)
        .await?;

        Ok(())
    }

    pub async fn delete_wallets(&mut self) -> DalResult<()> {
        sqlx::query!(
            r#"
            DELETE FROM via_wallets
            "#,
        )
        .instrument("delete_wallets")
        .execute(self.storage)
        .await?;

        Ok(())
    }
}
