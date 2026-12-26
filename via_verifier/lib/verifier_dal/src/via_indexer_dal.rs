use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::InstrumentExt,
};

use crate::{Verifier, VerifierDal, BTC_WATCH_OWNER_LOCK_KEY, WITHDRAWAL_INVALIDATION_LOCK_KEY};

pub const BTC_WATCH_OWNER: TransactionAdvisoryLock = TransactionAdvisoryLock::new(
    AdvisoryLockKey::BigInt(BTC_WATCH_OWNER_LOCK_KEY),
    "btc_watch_owner",
);

#[derive(Debug)]
pub struct ViaIndexerDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Verifier>,
}

impl ViaIndexerDal<'_, '_> {
    /// Lets only one verifier scan, header update, initialization or recovery run at a time.
    /// Call it inside the transaction that commits the work, before reading progress or fetching blocks.
    /// Work that can invalidate withdrawals must then call `lock_withdrawal_invalidation` before any wallet lock.
    // Graph-node's `rewind_or_truncate_with_conn` saves block pointer and indexed data in one transaction.
    // Via does same and holds lock while fetching too, because several tasks share one checkpoint:
    // https://github.com/graphprotocol/graph-node/blob/6838f4e3cf3607c5bc32ef705dd05aec1eb057ab/store/postgres/src/deployment_store.rs
    pub async fn lock_btc_watch(&mut self) -> DalResult<()> {
        BTC_WATCH_OWNER.acquire(self.storage).await
    }

    /// Blocks withdrawal work and proof or vote writes while this transaction may invalidate withdrawals.
    /// Take the scan lock first, then this lock, then any wallet lock.
    /// In any other order, two operations can wait for each other forever.
    pub async fn lock_withdrawal_invalidation(&mut self) -> DalResult<()> {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(WITHDRAWAL_INVALIDATION_LOCK_KEY)
            .instrument("btc_watch_invalidation_gate")
            .execute(&mut *self.storage)
            .await?;
        Ok(())
    }

    /// Commit the recovery marker before reporting the displaced block to the caller.
    pub async fn stop_at_replaced_block(
        &mut self,
        block: zksync_types::btc_block::BitcoinBlock,
    ) -> anyhow::Result<()> {
        self.lock_withdrawal_invalidation().await?;
        self.record_displaced_checkpoint(block).await?;
        Ok(())
    }

    /// A zero batch can also mean a deposit was observed but has no batch yet.
    /// Header cleanup may proceed only when the checkpoint covers the reader's effects.
    pub async fn ensure_watch_coverage(&mut self, height: Option<u32>) -> anyhow::Result<()> {
        let uncovered: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (SELECT 1 FROM via_transactions WHERE $1::bigint IS NULL OR l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_wallets WHERE $1::bigint IS NULL OR l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_votable_transactions
                           WHERE $1 IS NULL OR source_l1_block_number > $1 OR proof_l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_votes WHERE $1 IS NULL OR source_l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_withdrawal_inclusions WHERE $1 IS NULL OR block_height > $1)
            "#,
        )
        .bind(height.map(i64::from))
        .instrument("ensure_watch_coverage")
        .fetch_one(self.storage)
        .await?;
        anyhow::ensure!(!uncovered, "Bitcoin checkpoint does not cover stored verifier activity. Preserve the store and reconcile.");
        Ok(())
    }

    zksync_db_connection::bitcoin_checkpoint_queries!(watch, Verifier, stop_at_replaced_block);
}
