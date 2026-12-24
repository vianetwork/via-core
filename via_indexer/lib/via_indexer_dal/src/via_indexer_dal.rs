use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::{InstrumentExt, Instrumented},
};

use crate::Indexer;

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
    /// A missing checkpoint alone cannot distinguish a fresh database from a partial restore.
    async fn is_empty(&mut self) -> DalResult<bool> {
        sqlx::query_scalar!(
            r#"
            SELECT NOT (
                EXISTS (SELECT 1 FROM indexer_metadata)
                OR EXISTS (SELECT 1 FROM via_wallets)
                OR EXISTS (SELECT 1 FROM deposits)
                OR EXISTS (SELECT 1 FROM withdrawals)
            ) AS "empty!"
            "#
        )
        .instrument("is_empty")
        .fetch_one(self.storage)
        .await
    }

    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "stopped");

    /// Only a new installation may start from bootstrap without an explicit reset.
    pub async fn history_checkpoint(
        &mut self,
        module: &str,
    ) -> DalResult<Option<zksync_types::btc_block::ScanCheckpoint>> {
        let checkpoint = self.read_checkpoint(module).await?;
        if checkpoint.is_none() && !self.is_empty().await? {
            return Err(Instrumented::new("history_checkpoint").constraint_error(anyhow::anyhow!(
                "Missing or zero history checkpoint. History preserved."
            )));
        }
        Ok(checkpoint)
    }

    pub async fn stop_history(&mut self, module: &str) -> DalResult<()> {
        sqlx::query!("UPDATE indexer_metadata SET stopped = TRUE WHERE module = $1", module)
            .instrument("stop_history")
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
