use anyhow::{ensure, Context};
use zksync_db_connection::{
    advisory_lock::{AdvisoryLockKey, TransactionAdvisoryLock},
    connection::Connection,
    error::DalResult,
    instrument::InstrumentExt,
};
use zksync_types::{btc_block::ScanCheckpoint, via_wallet::SystemWalletsDetails};

use crate::{Verifier, VerifierDal, BTC_WATCH_OWNER_LOCK_KEY, WITHDRAWAL_INVALIDATION_LOCK_KEY};

pub const BTC_WATCH_OWNER: TransactionAdvisoryLock = TransactionAdvisoryLock::new(
    AdvisoryLockKey::BigInt(BTC_WATCH_OWNER_LOCK_KEY),
    "btc_watch_owner",
);

pub const PAYMENT_MODULE: &str = "via_btc_withdrawals";

/// Payment evidence can advance alone while a missing proof prevents a complete scan.
/// The proof position remains the limit for every decision that can spend funds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchPositions {
    pub proof: ScanCheckpoint,
    pub payments: Option<ScanCheckpoint>,
}

impl WatchPositions {
    pub fn iter(self) -> impl Iterator<Item = ScanCheckpoint> {
        std::iter::once(self.proof).chain(self.payments)
    }
}

#[derive(Debug)]
pub struct ViaIndexerDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Verifier>,
}

impl ViaIndexerDal<'_, '_> {
    /// Read both positions under reader ownership so a rejoin cannot occur between the reads.
    pub async fn watch_positions(&mut self) -> anyhow::Result<Option<WatchPositions>> {
        let proof = self.read_checkpoint("via_btc_watch").await?;
        let payments = self.read_checkpoint(PAYMENT_MODULE).await?;
        let Some(proof) = proof else {
            ensure!(payments.is_none(), "Missing proof position for saved payment evidence");
            return Ok(None);
        };
        if let Some(paid) = payments {
            ensure!(
                paid.block.height > proof.block.height,
                "Invalid payment position relative to proofs"
            );
            for block in [paid.block, paid.through()] {
                let end = proof.through();
                ensure!(
                    end.height != block.height || end == block,
                    "Conflicting saved Bitcoin evidence"
                );
            }
        }
        Ok(Some(WatchPositions { proof, payments }))
    }

    pub async fn advance_payments(
        &mut self,
        next: ScanCheckpoint,
        wallets: &SystemWalletsDetails,
    ) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Payment evidence requires a scan transaction");
        let saved = self.watch_positions().await?.context("Missing proof position")?;
        let previous = saved.payments.unwrap_or(saved.proof);
        ensure!(next.block.height > previous.block.height, "Payment scan did not advance");
        if saved.payments.is_none() {
            self.init_checkpoint(PAYMENT_MODULE, next).await?;
            if !wallets.0.is_empty() {
                self.insert_wallets(wallets, next.block.height.into()).await?;
            }
        } else {
            self.advance_checkpoint(PAYMENT_MODULE, next, wallets).await?;
        }
        Ok(())
    }

    pub async fn advance_proofs(
        &mut self,
        positions: WatchPositions,
        next: ScanCheckpoint,
        wallets: &SystemWalletsDetails,
    ) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Proof progress requires a scan transaction");
        let Some(paid) = positions.payments else {
            return Ok(self.advance_checkpoint("via_btc_watch", next, wallets).await?);
        };
        ensure!(next.block.height <= paid.block.height, "Proof replay ran past saved payments");
        // A scan ends at its first wallet change. Replay must agree with the history payments used.
        let height = i64::from(next.block.height);
        let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT role, address, tx_hash, l1_block_number FROM via_wallets
             WHERE l1_block_number > $1 AND l1_block_number <= $2",
        )
        .bind(i64::from(positions.proof.block.height))
        .bind(height)
        .instrument("check_replayed_wallets")
        .fetch_all(self.storage)
        .await?;
        ensure!(
            rows.len() == wallets.0.len()
                && wallets.0.iter().all(|(role, wallet)| {
                    let addresses = wallet
                        .addresses
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    rows.contains(&(role.to_string(), addresses, wallet.txid.to_string(), height))
                }),
            "Wallet history differs from payment evidence through Bitcoin block {height}"
        );
        if next.block.height == paid.block.height {
            ensure!(
                next.block == paid.block,
                "Payment and proof scans reached different Bitcoin blocks"
            );
            let end = next.through();
            let held = paid.through();
            ensure!(
                end.height > held.height || end == held,
                "Missing Bitcoin proposal dependency at rejoin"
            );
            let removed = sqlx::query("DELETE FROM via_indexer_metadata WHERE module = $1")
                .bind(PAYMENT_MODULE)
                .instrument("finish_payment_scan")
                .execute(self.storage)
                .await?;
            ensure!(removed.rows_affected() == 1, "Missing payment position during proof replay");
        }
        self.advance_checkpoint("via_btc_watch", next, &SystemWalletsDetails::default()).await?;
        Ok(())
    }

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
        let payments = self.read_checkpoint(PAYMENT_MODULE).await?;
        let observed = payments.map(|saved| saved.block.height).or(height);
        let uncovered: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (SELECT 1 FROM via_transactions WHERE $1::bigint IS NULL OR l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_wallets WHERE $2::bigint IS NULL OR l1_block_number > $2)
                OR EXISTS (SELECT 1 FROM via_votable_transactions
                           WHERE $1 IS NULL OR source_l1_block_number > $1 OR proof_l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_votes WHERE $1 IS NULL OR source_l1_block_number > $1)
                OR EXISTS (SELECT 1 FROM via_withdrawal_inclusions WHERE $2 IS NULL OR block_height > $2)
            "#,
        )
        .bind(height.map(i64::from))
        .bind(observed.map(i64::from))
        .instrument("ensure_watch_coverage")
        .fetch_one(self.storage)
        .await?;
        anyhow::ensure!(!uncovered, "Bitcoin checkpoint does not cover stored verifier activity. Preserve the store and reconcile.");
        Ok(())
    }

    zksync_db_connection::bitcoin_checkpoint_queries!(
        watch,
        Verifier,
        stop_at_replaced_block,
        PAYMENT_MODULE
    );
}
