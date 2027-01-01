use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::InstrumentExt,
};
use zksync_types::btc_block::BitcoinBlock;

use crate::{Core, CoreDal};

pub const BTC_WATCH_OWNER_LOCK_NAMESPACE: i32 = 1464095563;
const BTC_WATCH_OWNER_LOCK_RESOURCE: i32 = 0;
pub const BTC_WATCH_OWNER: TransactionAdvisoryLock = TransactionAdvisoryLock::new(
    AdvisoryLockKey::Pair(
        BTC_WATCH_OWNER_LOCK_NAMESPACE,
        BTC_WATCH_OWNER_LOCK_RESOURCE,
    ),
    "btc_watch_owner",
)
.report_latency();

#[derive(Debug)]
pub struct ViaIndexerDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Core>,
}

impl ViaIndexerDal<'_, '_> {
    /// Only unexecuted deposits belong exclusively to the reader.
    /// Earlier external nodes could import executions independently of the watch.
    pub async fn ensure_watch_coverage(&mut self, height: Option<u32>) -> anyhow::Result<()> {
        let uncovered: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (SELECT 1 FROM via_wallets WHERE $1::bigint IS NULL OR l1_block_number > $1)
                OR EXISTS (
                    SELECT 1 FROM transactions
                    WHERE is_priority AND priority_op_id IS NOT NULL
                      AND miniblock_number IS NULL AND l1_batch_number IS NULL
                      AND ($1 IS NULL OR l1_block_number > $1 OR COALESCE(l1_block_number, 0) <= 0
                           OR octet_length(signature) IS DISTINCT FROM 32)
                )
            "#,
        )
        .bind(height.map(i64::from))
        .instrument("ensure_watch_coverage")
        .fetch_one(self.storage)
        .await?;
        anyhow::ensure!(!uncovered, "Bitcoin checkpoint does not cover stored wallets or pending deposits. Preserve the store and reconcile.");
        Ok(())
    }

    /// Lets only one main-node Bitcoin scan, initialization or admission run at a time.
    /// Call it inside the transaction that commits the work, before reading progress, fetching blocks or taking other locks.
    /// The key is a two-integer pair with its own first number, so it collides neither with the verifier's
    /// bigint keys nor with its two-integer wallet-session keys.
    // Graph Node's `DeploymentStore::rewind_or_truncate_with_conn` saves indexed data and block pointer under one owner.
    // Via retains separate tasks, so they share this transaction owner through Bitcoin fetches.
    // https://github.com/graphprotocol/graph-node/blob/6838f4e3cf3607c5bc32ef705dd05aec1eb057ab/store/postgres/src/deployment_store.rs
    pub async fn lock_btc_watch(&mut self) -> anyhow::Result<()> {
        BTC_WATCH_OWNER
            .acquire(self.storage)
            .await
            .map_err(Into::into)
    }

    pub async fn stop_at(&mut self, block: BitcoinBlock) -> DalResult<()> {
        self.storage
            .via_l1_block_dal()
            .record_stop(block.height)
            .await
    }

    zksync_db_connection::bitcoin_checkpoint_queries!(watch, Core);
}
