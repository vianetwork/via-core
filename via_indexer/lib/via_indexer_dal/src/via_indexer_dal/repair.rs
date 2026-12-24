use anyhow::{ensure, Context};
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::ScanCheckpoint;

use super::{ancestry::hash_bytes, ViaIndexerDal};

#[derive(Debug, thiserror::Error)]
#[error("{0}. Preserve history and reconcile.")]
pub struct IncompleteHistory(pub &'static str);

#[derive(Debug)]
pub enum History {
    Ready(ScanCheckpoint),
    Repair(Repair),
}

#[derive(Debug)]
pub struct Repair {
    pub id: i64,
    pub original: ScanCheckpoint,
    pub target: u32,
    pub rebuild: bool,
    pub replay_from: Option<u32>,
}

impl ViaIndexerDal<'_, '_> {
    pub async fn history(&mut self, module: &str) -> anyhow::Result<Option<History>> {
        let Some((original, stopped)) = self.checkpoint_state(module).await? else {
            return Ok(None);
        };
        if !stopped {
            return Ok(Some(History::Ready(original)));
        }
        let row = sqlx::query!(
            "SELECT p.id, p.rebuild, p.target, p.replay_from, p.conflict
             FROM history_repairs p JOIN indexer_metadata m USING (module)
             WHERE p.module = $1 AND p.published_at IS NULL AND m.stopped
               AND (p.last_indexer_l1_block, p.last_indexer_l1_hash, p.required_l1_block, p.required_l1_hash)
                IS NOT DISTINCT FROM
                   (m.last_indexer_l1_block, m.last_indexer_l1_hash, m.required_l1_block, m.required_l1_hash)",
            module
        )
        .instrument("pending_history_repair")
        .fetch_optional(self.storage)
        .await?
        .context("Bitcoin history stopped after a replaced block without matching recovery evidence. Preserve history and reconcile.")?;
        if let Some(reason) = row.conflict {
            anyhow::bail!(
                "History repair {} paused. {reason}. Preserve both copies and reconcile.",
                row.id
            );
        }
        Ok(Some(History::Repair(Repair {
            id: row.id,
            original,
            target: row.target.try_into()?,
            rebuild: row.rebuild,
            replay_from: row.replay_from.map(u32::try_from).transpose()?,
        })))
    }

    /// Compare counts by block at startup and before publishing a repair.
    /// Equal counts cannot detect a change to the contents of a row at the same height.
    pub async fn rebuild_target(
        &mut self,
        saved: Option<ScanCheckpoint>,
    ) -> anyhow::Result<Option<u32>> {
        let row = sqlx::query!(
            r#"
            WITH effects AS (
                SELECT block_number AS height, 1 AS kind FROM deposits
                UNION ALL SELECT block_number, 2 FROM withdrawals
                UNION ALL SELECT l1_block_number, 3 FROM via_wallets
            ), actual AS (
                SELECT height, count(*) FILTER (WHERE kind=1) AS deposits,
                       count(*) FILTER (WHERE kind=2) AS withdrawals,
                       count(*) FILTER (WHERE kind=3) AS wallets
                FROM effects GROUP BY height
            ), expected AS (
                SELECT height, deposits, withdrawals, wallets FROM history_blocks
                WHERE deposits > 0 OR withdrawals > 0 OR wallets > 0
            ), coverage AS (
                SELECT max(a.height) AS newest, coalesce(bool_or(
                    (a.deposits, a.withdrawals, a.wallets)
                        IS DISTINCT FROM (e.deposits, e.withdrawals, e.wallets)
                ), FALSE) AS mismatch
                FROM actual a FULL JOIN expected e USING (height)
            )
            SELECT
                EXISTS(SELECT 1 FROM indexer_metadata) AS "metadata!",
                EXISTS(SELECT 1 FROM history_repairs WHERE published_at IS NULL) AS "pending!",
                (SELECT newest FROM coverage) AS newest,
                (SELECT mismatch FROM coverage) AS "mismatch!",
                count(*) AS "headers!", min(height) AS first, max(height) AS last,
                max(height) FILTER (WHERE deposits IS NOT NULL) AS scanned,
                count(deposits) AS "processed!",
                coalesce(bool_or(prev IS NOT NULL AND parent_hash <> prev), FALSE) AS "broken!"
            FROM (SELECT *, lag(hash) OVER (ORDER BY height) AS prev FROM history_blocks) AS path
            "#
        )
        .instrument("history_coverage")
        .fetch_one(self.storage)
        .await?;
        ensure!(
            !row.pending,
            "History position disagrees with a pending repair. Preserve both copies."
        );
        let Some(saved) = saved else {
            ensure!(
                !row.metadata && row.headers == 0 && row.newest.is_none(),
                "Missing or zero history checkpoint. History preserved."
            );
            return Ok(None);
        };
        let height = i64::from(saved.block.height);
        let (Some(first), Some(last)) = (row.first, row.last) else {
            // A hashed checkpoint from before the ledger needs an independent comparison.
            return Ok(Some(height.max(row.newest.unwrap_or_default()).try_into()?));
        };
        ensure!(
            !row.broken && row.headers == last - first + 1,
            IncompleteHistory("Missing or disconnected Bitcoin ancestry")
        );
        let target =
            height.max(row.newest.unwrap_or_default()).max(row.scanned.unwrap_or_default());
        if target != height
            || row.scanned != Some(height)
            || row.processed != height - first + 1
            || last != i64::from(saved.through().height)
            || row.mismatch
        {
            return Ok(Some(target.try_into()?));
        }
        self.check_position(saved).await?;
        Ok(None)
    }

    pub async fn check_position(&mut self, saved: ScanCheckpoint) -> anyhow::Result<()> {
        let height = i64::from(saved.block.height);
        let found = sqlx::query!(
            "SELECT height FROM history_blocks
             WHERE height = $1 AND hash = $2 AND deposits IS NOT NULL
               AND (required_height, required_hash) IS NOT DISTINCT FROM ($3::bigint, $4::bytea)
               AND ($3 IS NULL OR EXISTS (SELECT 1 FROM history_blocks WHERE height = $3 AND hash = $4))",
            height, hash_bytes(&saved.block),
            saved.required.map(|b| i64::from(b.height)), saved.required.as_ref().map(hash_bytes)
        )
        .instrument("check_history_position")
        .fetch_optional(self.storage)
        .await?;
        ensure!(
            found.is_some(),
            IncompleteHistory("Saved Bitcoin position differs from the stored path")
        );
        Ok(())
    }

    /// Commit this barrier before any replay. A prior stop has no implicit permission to recover.
    pub async fn pause_history(
        &mut self,
        module: &str,
        rebuild_target: Option<u32>,
    ) -> anyhow::Result<i64> {
        ensure!(self.storage.in_transaction(), "Pausing history requires the history lock");
        let row = sqlx::query!(
            "WITH saved AS (
                 SELECT * FROM indexer_metadata WHERE module = $1 AND NOT stopped FOR UPDATE
             ), repair AS (
                 INSERT INTO history_repairs
                     (module, last_indexer_l1_block, updated_at, last_indexer_l1_hash,
                      required_l1_block, required_l1_hash, stopped, rebuild, target)
                 SELECT module, last_indexer_l1_block, updated_at, last_indexer_l1_hash,
                        required_l1_block, required_l1_hash, stopped, $2::bigint IS NOT NULL,
                        coalesce($2, last_indexer_l1_block)
                 FROM saved RETURNING id
             )
             UPDATE indexer_metadata SET stopped = TRUE FROM repair WHERE module = $1 RETURNING repair.id",
            module, rebuild_target.map(i64::from)
        )
        .instrument("pause_history")
        .fetch_one(self.storage)
        .await?;
        Ok(row.id)
    }

    pub async fn dispute(&mut self, id: i64, reason: &str) -> anyhow::Result<()> {
        sqlx::query!(
            "UPDATE public.history_repairs SET conflict = $2
             WHERE id = $1 AND published_at IS NULL AND conflict IS NULL RETURNING id",
            id,
            reason
        )
        .instrument("dispute_history_repair")
        .fetch_one(self.storage)
        .await?;
        Ok(())
    }

    pub async fn reserve_replay(&mut self, id: i64, replay_from: u32) -> anyhow::Result<()> {
        sqlx::query!(
            "UPDATE history_repairs SET replay_from = $2
             WHERE id = $1 AND published_at IS NULL AND conflict IS NULL AND (replay_from IS NULL OR NOT rebuild)
               AND NOT EXISTS (SELECT 1 FROM via_history_rebuild.indexer_metadata)
               AND NOT EXISTS (SELECT 1 FROM via_history_rebuild.history_blocks)
               AND NOT EXISTS (SELECT 1 FROM via_history_rebuild.via_wallets)
               AND NOT EXISTS (SELECT 1 FROM via_history_rebuild.deposits)
               AND NOT EXISTS (SELECT 1 FROM via_history_rebuild.withdrawals)
             RETURNING id",
            id, i64::from(replay_from)
        )
        .instrument("reserve_history_replay")
        .fetch_one(self.storage)
        .await
        .context("History replay tables are already in use. Preserve both copies.")?;
        Ok(())
    }

    /// Only the opening wallets and the retained dependency path are needed to replay a suffix.
    pub async fn seed_fork(
        &mut self,
        module: &str,
        repair: &Repair,
        anchor: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        let height = anchor.block.height;
        if repair.replay_from.is_some() {
            // A second fork can replace the seed itself. Start from the untouched visible history.
            ensure!(!repair.rebuild, "Cannot discard a restore comparison");
            self.clear_replay().await?;
        }
        self.reserve_replay(repair.id, height.checked_add(1).context("Replay height overflow")?)
            .await?;
        sqlx::query!(
            "WITH wallets AS (
                INSERT INTO via_history_rebuild.via_wallets (role, address, tx_hash, l1_block_number)
                SELECT DISTINCT ON (role) role, address, tx_hash, l1_block_number FROM via_wallets
                WHERE l1_block_number <= $1 ORDER BY role, l1_block_number DESC, id DESC
             )
             INSERT INTO via_history_rebuild.history_blocks (height, hash, parent_hash)
             SELECT height, hash, parent_hash FROM history_blocks WHERE height > $1 AND height <= $2",
            i64::from(height), i64::from(anchor.through().height)
        )
        .instrument("seed_history_replay")
        .execute(self.storage)
        .await?;
        self.use_rebuild().await?;
        self.init_checkpoint(module, anchor).await?;
        Ok(())
    }

    /// Keep the verified part of a rebuild if Bitcoin changes before publication.
    pub async fn rewind_rebuild(
        &mut self,
        module: &str,
        anchor: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Rewinding a rebuild requires a transaction");
        sqlx::query!(
            "WITH d AS (DELETE FROM via_history_rebuild.deposits WHERE block_number > $1),
                  w AS (DELETE FROM via_history_rebuild.withdrawals WHERE block_number > $1),
                  v AS (DELETE FROM via_history_rebuild.via_wallets WHERE l1_block_number > $1),
                  b AS (DELETE FROM via_history_rebuild.history_blocks WHERE height > $2)
             UPDATE via_history_rebuild.history_blocks
             SET deposits = NULL, withdrawals = NULL, wallets = NULL,
                 required_height = NULL, required_hash = NULL
             WHERE height > $1 AND height <= $2",
            i64::from(anchor.block.height),
            i64::from(anchor.through().height)
        )
        .instrument("rewind_history_rebuild")
        .execute(self.storage)
        .await?;
        self.use_rebuild().await?;
        self.advance_checkpoint(module, anchor, &Default::default()).await?;
        Ok(())
    }

    pub async fn replay_position(&mut self, module: &str) -> anyhow::Result<ScanCheckpoint> {
        let r = sqlx::query!(
            "SELECT last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash
             FROM via_history_rebuild.indexer_metadata WHERE module = $1 AND NOT stopped",
            module
        )
        .instrument("history_replay_position")
        .fetch_one(self.storage)
        .await?;
        ScanCheckpoint::from_storage(
            r.last_indexer_l1_block,
            r.last_indexer_l1_hash,
            r.required_l1_block,
            r.required_l1_hash,
        )
    }

    /// Limit unqualified writer queries to the replay tables for this transaction.
    pub async fn use_rebuild(&mut self) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Replay requires a history transaction");
        sqlx::query("SET LOCAL search_path TO pg_catalog, via_history_rebuild, pg_temp")
            .instrument("use_history_rebuild")
            .execute(self.storage)
            .await?;
        Ok(())
    }
}
