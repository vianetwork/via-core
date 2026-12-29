use anyhow::Context;
use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::{InstrumentExt, Instrumented},
};
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use crate::{ConnectionPool, Indexer, IndexerDal};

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

    // A retry can follow a lost commit reply or an explicit reset on another connection.
    // Repeating the same stop is safe only while the original checkpoint still owns the row.
    pub async fn stop_history(&mut self, module: &str, saved: ScanCheckpoint) -> DalResult<()> {
        let (height, hash, required_height, required_hash) = saved.into_storage();
        let updated = sqlx::query!(
            "UPDATE indexer_metadata SET stopped = TRUE WHERE module = $1
             AND last_indexer_l1_block = $2 AND last_indexer_l1_hash = $3
             AND required_l1_block IS NOT DISTINCT FROM $4
             AND required_l1_hash IS NOT DISTINCT FROM $5",
            module,
            height,
            hash,
            required_height,
            required_hash,
        )
        .instrument("stop_history")
        .execute(self.storage)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(Instrumented::new("stop_history").constraint_error(anyhow::anyhow!(
                "Missing or changed history checkpoint for {module}"
            )));
        }
        Ok(())
    }

    pub async fn commit_displacement(
        mut owner: Connection<'_, Indexer>,
        module: &'static str,
        saved: ScanCheckpoint,
        block: BitcoinBlock,
    ) -> anyhow::Result<()> {
        async {
            owner.via_indexer_dal().stop_history(module, saved).await?;
            owner.commit().await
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
            let mut owner = HISTORY_OWNER.begin(&mut storage).await?;
            owner.via_indexer_dal().stop_history(pending.module, pending.saved).await?;
            owner.commit().await?;
            Ok(())
        };
        if zksync_db_connection::via_btc::retry_marker(period, shutdown, save).await {
            return block.replaced();
        }
        error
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
