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
    zksync_db_connection::bitcoin_checkpoint_queries!("indexer_metadata", "stopped");

    /// Check the history tables once at startup under the history lock.
    /// A missing scan position permits bootstrap only when all four tables are empty.
    pub async fn history_checkpoint(
        &mut self,
        module: &str,
    ) -> DalResult<Option<zksync_types::btc_block::ScanCheckpoint>> {
        let checkpoint = self.read_checkpoint(module).await?;
        let height = checkpoint.map(|saved| i64::from(saved.block.height));
        let uncovered = sqlx::query_scalar!(
            r#"
            SELECT (
                ($1::BIGINT IS NULL AND EXISTS (SELECT 1 FROM indexer_metadata))
                OR EXISTS (SELECT 1 FROM via_wallets WHERE $1 IS NULL OR l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM deposits WHERE $1 IS NULL OR block_number > $1)
                OR EXISTS (SELECT 1 FROM withdrawals WHERE $1 IS NULL OR block_number > $1)
            ) AS "uncovered!"
            "#,
            height
        )
        .instrument("history_checkpoint")
        .report_latency()
        .fetch_one(self.storage)
        .await?;
        if uncovered {
            let reason = match height {
                Some(height) => anyhow::anyhow!(
                    "Payment or wallet rows above saved Bitcoin block {height}. Preserve history and reconcile."
                ),
                None => anyhow::anyhow!("Missing or zero history checkpoint. History preserved."),
            };
            return Err(Instrumented::new("history_checkpoint").constraint_error(reason));
        }
        Ok(checkpoint)
    }

    pub async fn stop_history(&mut self, module: &str) -> DalResult<()> {
        let updated =
            sqlx::query!("UPDATE indexer_metadata SET stopped = TRUE WHERE module = $1", module)
                .instrument("stop_history")
                .execute(self.storage)
                .await?;
        if updated.rows_affected() != 1 {
            return Err(Instrumented::new("stop_history")
                .constraint_error(anyhow::anyhow!("Missing history checkpoint for {module}")));
        }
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
