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

    pub async fn init_indexer_metadata(&mut self, module: &str, l1_block: u32) -> DalResult<()> {
        sqlx::query!(
            r#"
            INSERT INTO indexer_metadata (last_indexer_l1_block, module, updated_at)
            VALUES ($1, $2, NOW())
            "#,
            i64::from(l1_block),
            module,
        )
        .instrument("init_indexer_metadata")
        .with_arg("module", &module)
        .with_arg("bootstrap_height", &l1_block)
        .report_latency()
        .execute(self.storage)
        .await?;

        Ok(())
    }

    pub async fn update_last_processed_l1_block(
        &mut self,
        module: &str,
        l1_block: u32,
    ) -> DalResult<()> {
        let result = sqlx::query!(
            r#"
            UPDATE indexer_metadata
            SET
                last_indexer_l1_block = $1,
                updated_at = NOW()
            WHERE
                module = $2
            "#,
            i64::from(l1_block),
            module,
        )
        .instrument("update_last_processed_l1_block")
        .report_latency()
        .execute(self.storage)
        .await?;

        if result.rows_affected() != 1 {
            return Err(Instrumented::new("update_last_processed_l1_block")
                .constraint_error(anyhow::anyhow!("Missing history checkpoint for {module}")));
        }
        Ok(())
    }

    /// Only a new installation may start from bootstrap without an explicit reset.
    pub async fn get_last_processed_l1_block(&mut self, module: &str) -> DalResult<Option<u32>> {
        let record = sqlx::query!(
            r#"
            SELECT
                last_indexer_l1_block
            FROM
                indexer_metadata
            WHERE
                module = $1
            "#,
            module,
        )
        .instrument("get_last_processed_l1_block")
        .report_latency()
        .fetch_optional(self.storage)
        .await?;

        let query = Instrumented::new("get_last_processed_l1_block");
        match record.map(|r| r.last_indexer_l1_block) {
            None if self.is_empty().await? => Ok(None),
            None | Some(0) => Err(query.constraint_error(anyhow::anyhow!(
                "Missing or zero history checkpoint. History preserved."
            ))),
            Some(height) => u32::try_from(height).map(Some).map_err(|_| {
                query.constraint_error(anyhow::anyhow!("Invalid history checkpoint {height}"))
            }),
        }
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
}
