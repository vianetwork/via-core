use anyhow::{ensure, Context};
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::ScanCheckpoint;

use super::{ancestry::hash_bytes, Repair, ViaIndexerDal};

/// The caller commits either outcome and rolls back on an error.
#[derive(Debug)]
#[must_use]
pub enum Publication {
    Disputed(String),
    /// Check the active Bitcoin branch once more before the commit.
    Staged,
}

impl ViaIndexerDal<'_, '_> {
    async fn shares_replay_block(&mut self, height: u32) -> anyhow::Result<bool> {
        Ok(sqlx::query!(
            "SELECT height FROM history_blocks
             JOIN via_history_rebuild.history_blocks USING (height, hash, parent_hash)
             WHERE height = $1",
            i64::from(height)
        )
        .instrument("shared_replay_block")
        .fetch_optional(self.storage)
        .await?
        .is_some())
    }

    /// Compare Bitcoin-derived fields only. Wallet row IDs and database insert times differ on replay.
    /// The timestamp in deposits is Bitcoin block time and is part of the payment.
    async fn restore_conflict(&mut self, repair: &Repair) -> anyhow::Result<Option<String>> {
        let saved = repair.original;
        Ok(sqlx::query_scalar!(
            r#"
            SELECT CASE
                -- A later restore can add work beyond the planned replay.
                -- A proposal header alone does not mean the reader processed that block.
                WHEN EXISTS (SELECT 1 FROM history_effects WHERE height > $5)
                  OR (SELECT max(height) FROM history_blocks WHERE deposits IS NOT NULL) > $5
                    THEN 'history beyond the replay target'
                WHEN NOT EXISTS (
                    SELECT 1 FROM via_history_rebuild.history_blocks
                    WHERE height = $1 AND hash = $2 AND deposits IS NOT NULL
                      AND (required_height, required_hash) IS NOT DISTINCT FROM ($3::bigint, $4::bytea)
                ) THEN 'saved Bitcoin position'
                WHEN EXISTS (
                    SELECT 1
                    FROM (SELECT * FROM deposits WHERE block_number <= $1) a
                    FULL JOIN (SELECT * FROM via_history_rebuild.deposits WHERE block_number <= $1) b
                        USING (tx_id)
                    WHERE ROW(a.*) IS DISTINCT FROM ROW(b.*)
                ) THEN 'deposits'
                WHEN EXISTS (
                    SELECT 1
                    FROM (SELECT * FROM withdrawals WHERE block_number <= $1) a
                    FULL JOIN (SELECT * FROM via_history_rebuild.withdrawals WHERE block_number <= $1) b
                        USING (tx_id, vout)
                    WHERE (a.tx_id, a.id, a.receiver, a.l2_tx_log_index, a.value, a.block_number, a.timestamp)
                       IS DISTINCT FROM
                          (b.tx_id, b.id, b.receiver, b.l2_tx_log_index, b.value, b.block_number, b.timestamp)
                ) THEN 'withdrawals'
                WHEN EXISTS (
                    SELECT 1
                    FROM (
                        SELECT *, row_number() OVER (PARTITION BY l1_block_number, role ORDER BY id) AS ord
                        FROM via_wallets WHERE l1_block_number <= $1
                    ) a FULL JOIN (
                        SELECT *, row_number() OVER (PARTITION BY l1_block_number, role ORDER BY id) AS ord
                        FROM via_history_rebuild.via_wallets WHERE l1_block_number <= $1
                    ) b USING (role, address, tx_hash, l1_block_number, ord)
                    WHERE a.id IS NULL OR b.id IS NULL
                ) THEN 'wallets'
                WHEN EXISTS (SELECT 1 FROM history_blocks) AND EXISTS (
                    SELECT 1
                    FROM (SELECT * FROM history_blocks WHERE height <= coalesce($3, $1)) a
                    FULL JOIN (SELECT * FROM via_history_rebuild.history_blocks WHERE height <= coalesce($3, $1)) b
                        USING (height)
                    WHERE CASE WHEN a.height <= $1 THEN ROW(a.*) IS DISTINCT FROM ROW(b.*)
                               ELSE (a.hash, a.parent_hash) IS DISTINCT FROM (b.hash, b.parent_hash)
                          END
                ) THEN 'stored Bitcoin ancestry'
            END AS "conflict?"
            "#,
            i64::from(saved.block.height), hash_bytes(&saved.block),
            saved.required.map(|b| i64::from(b.height)), saved.required.as_ref().map(hash_bytes),
            i64::from(repair.target)
        )
        .instrument("compare_restored_history")
        .fetch_one(self.storage)
        .await?)
    }

    /// Keep the agreeing prefix in place with its original row IDs and timestamps.
    pub async fn publish_replay(
        &mut self,
        repair: &Repair,
        next: ScanCheckpoint,
        search_limit: u32,
    ) -> anyhow::Result<Publication> {
        ensure!(self.storage.in_transaction(), "Publishing history requires a transaction");
        ensure!(next.block.height == repair.target, "Incomplete history replay");
        let (first, conflict) = if repair.rebuild {
            let saved = repair.original.block.height;
            let conflict = self.restore_conflict(repair).await?.map(|reason| {
                format!(
                    "History rebuild conflict ({reason}). Saved block {saved}, replay target {}",
                    repair.target
                )
            });
            (i64::from(saved) + 1, conflict)
        } else {
            let first = repair.replay_from.context("Missing fork replay start")?;
            // A wallet decision can move the replay start below the search limit.
            // A second fork above that start must still share the block at the limit.
            let boundary = repair.original.through().height.saturating_sub(search_limit);
            let crossed = first <= boundary && !self.shares_replay_block(boundary).await?;
            let conflict = crossed.then(|| {
                "Bitcoin fork exceeds the history repair limit or lacks a shared block there"
                    .to_owned()
            });
            (i64::from(first), conflict)
        };
        if let Some(reason) = conflict {
            self.dispute(repair.id, &reason).await?;
            return Ok(Publication::Disputed(reason));
        }
        self.check_original(repair).await?;
        ensure!(self.replay_position(repair).await? == next, "History changed before publication");
        self.check_replay(repair, next).await?;
        let (height, hash, required, required_hash) = next.into_storage();
        // Recheck both identities while acquiring the right to publish this exact copy.
        sqlx::query!(
            "WITH resumed AS (UPDATE indexer_metadata m SET last_indexer_l1_block = $2, last_indexer_l1_hash = $3,
                    required_l1_block = $4, required_l1_hash = $5, updated_at = now(), stopped = FALSE, repair_token = NULL
             FROM history_repairs p, via_history_rebuild.indexer_metadata c
             WHERE p.id = $1 AND p.published_at IS NULL AND p.conflict IS NULL AND m.stopped
               AND m.module = p.module AND m.module = c.module AND NOT c.stopped
               AND m.repair_token = p.repair_token AND c.repair_token = p.repair_token
               AND c.replay_from = p.replay_from AND p.replay_from = $6 AND p.target = $2
               AND p.rebuild = $7 AND m.updated_at = p.updated_at
               AND (m.last_indexer_l1_block, m.last_indexer_l1_hash, m.required_l1_block, m.required_l1_hash)
                IS NOT DISTINCT FROM
                   (p.last_indexer_l1_block, p.last_indexer_l1_hash, p.required_l1_block, p.required_l1_hash)
               AND (c.last_indexer_l1_block, c.last_indexer_l1_hash, c.required_l1_block, c.required_l1_hash)
                IS NOT DISTINCT FROM ($2, $3, $4, $5)
             RETURNING p.id)
             UPDATE history_repairs p SET published_at = now() FROM resumed
             WHERE p.id = resumed.id AND p.published_at IS NULL AND p.conflict IS NULL RETURNING p.id",
            repair.id, height, hash, required, required_hash, repair.replay_from.map(i64::from), repair.rebuild
        )
        .instrument("publish_history_position")
        .fetch_one(self.storage)
        .await
        .context("History changed before publication")?;

        // Archive and insert in separate statements so the old keys are free before reuse.
        sqlx::query!(
            "WITH removed_deposits AS (DELETE FROM deposits WHERE block_number >= $1 RETURNING *),
                  removed_withdrawals AS (DELETE FROM withdrawals WHERE block_number >= $1 RETURNING *),
                  removed_wallets AS (DELETE FROM via_wallets WHERE l1_block_number >= $1 RETURNING *),
                  removed_blocks AS (DELETE FROM history_blocks WHERE height >= $1 RETURNING *),
                  payments AS (INSERT INTO archived_deposits SELECT $2, d.* FROM removed_deposits d),
                  payouts AS (INSERT INTO archived_withdrawals SELECT $2, w.* FROM removed_withdrawals w),
                  wallets AS (INSERT INTO archived_wallets SELECT $2, v.* FROM removed_wallets v)
             INSERT INTO archived_blocks SELECT $2, b.* FROM removed_blocks b",
            first,
            repair.id
        )
        .instrument("archive_history_suffix")
        .execute(self.storage)
        .await?;
        sqlx::query!(
            "WITH payments AS (
                INSERT INTO deposits SELECT * FROM via_history_rebuild.deposits WHERE block_number >= $1
             ), payouts AS (
                INSERT INTO withdrawals SELECT * FROM via_history_rebuild.withdrawals WHERE block_number >= $1
             ), wallets AS (
                INSERT INTO via_wallets (role, address, tx_hash, created_at, l1_block_number)
                SELECT role, address, tx_hash, created_at, l1_block_number FROM via_history_rebuild.via_wallets
                WHERE l1_block_number >= $1 ORDER BY l1_block_number, id
             )
             INSERT INTO history_blocks SELECT * FROM via_history_rebuild.history_blocks
             WHERE height >= $1 OR NOT EXISTS (SELECT 1 FROM history_blocks)",
            first
        )
        .instrument("publish_history_suffix")
        .execute(self.storage)
        .await?;
        self.clear_replay().await?;
        ensure!(
            self.rebuild_target(Some(next)).await?.is_none(),
            "Published history is incomplete"
        );
        Ok(Publication::Staged)
    }

    pub(super) async fn clear_replay(&mut self) -> anyhow::Result<()> {
        sqlx::query!(
            "WITH d AS (DELETE FROM via_history_rebuild.deposits),
                  w AS (DELETE FROM via_history_rebuild.withdrawals),
                  v AS (DELETE FROM via_history_rebuild.via_wallets),
                  b AS (DELETE FROM via_history_rebuild.history_blocks)
             DELETE FROM via_history_rebuild.indexer_metadata"
        )
        .instrument("clear_history_replay")
        .execute(self.storage)
        .await?;
        Ok(())
    }
}
