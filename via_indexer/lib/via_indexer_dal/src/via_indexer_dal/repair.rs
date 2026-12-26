use anyhow::{ensure, Context};
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use super::{ancestry::hash_bytes, ViaIndexerDal};
use crate::{Connection, Indexer, IndexerDal};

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
             FROM history_repairs p JOIN indexer_metadata m USING (module, repair_token, updated_at)
             WHERE p.module = $1 AND p.published_at IS NULL AND m.stopped AND NOT p.stopped
               AND (p.rebuild OR p.target = p.last_indexer_l1_block)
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

    /// A failed write or lost commit reply must retain the replacement even if Bitcoin switches back.
    pub async fn commit_displacement(
        mut owner: Connection<'_, Indexer>,
        module: &str,
        block: BitcoinBlock,
    ) -> anyhow::Result<()> {
        let saved = async {
            owner.via_indexer_dal().pause_history(module, None).await?;
            owner.commit().await?;
            anyhow::Ok(())
        };
        saved
            .await
            .context(ReplacedBlock(block))
            .context("Bitcoin history stop unconfirmed. Reconcile before restart.")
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
                      required_l1_block, required_l1_hash, stopped, rebuild, target, repair_token)
                 SELECT module, last_indexer_l1_block, updated_at, last_indexer_l1_hash,
                        required_l1_block, required_l1_hash, stopped, $2::bigint IS NOT NULL,
                        coalesce($2, last_indexer_l1_block), gen_random_uuid()
                 FROM saved RETURNING id, repair_token
             )
             UPDATE indexer_metadata SET stopped = TRUE, repair_token = repair.repair_token
             FROM repair WHERE module = $1 RETURNING repair.id",
            module,
            rebuild_target.map(i64::from)
        )
        .instrument("pause_history")
        .fetch_optional(self.storage)
        .await?
        .with_context(|| format!("Missing history checkpoint or already stopped for {module}"))?;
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
        self.bind_replay(repair.id).await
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
             SET deposits = NULL, withdrawals = NULL, wallets = NULL, effect_hash = NULL,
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

    pub async fn bind_replay(&mut self, id: i64) -> anyhow::Result<()> {
        sqlx::query!(
            "UPDATE via_history_rebuild.indexer_metadata c
             SET repair_token = p.repair_token, replay_from = p.replay_from
             FROM public.history_repairs p
             WHERE p.id = $1 AND c.module = p.module AND p.published_at IS NULL
               AND p.repair_token IS NOT NULL AND p.replay_from IS NOT NULL
               AND c.repair_token IS NULL AND c.replay_from IS NULL RETURNING c.module",
            id
        )
        .instrument("bind_history_replay")
        .fetch_one(self.storage)
        .await?;
        Ok(())
    }

    pub async fn replay_position(&mut self, repair: &Repair) -> anyhow::Result<ScanCheckpoint> {
        let first = repair.replay_from.context("Missing history replay start")?;
        let r = sqlx::query!(
            "SELECT c.last_indexer_l1_block, c.last_indexer_l1_hash, c.required_l1_block, c.required_l1_hash
             FROM via_history_rebuild.indexer_metadata c
             JOIN history_repairs p USING (module, repair_token, replay_from)
             JOIN indexer_metadata m USING (module, repair_token)
             WHERE p.id = $1 AND p.published_at IS NULL AND p.conflict IS NULL AND m.stopped AND NOT c.stopped
               AND p.replay_from = $2 AND p.replay_from BETWEEN 1 AND p.target
               AND c.last_indexer_l1_block BETWEEN p.replay_from - 1 AND p.target",
            repair.id, i64::from(first)
        )
        .instrument("history_replay_position")
        .fetch_optional(self.storage)
        .await?
        .context("History replay does not match the stopped repair. Preserve both copies.")?;
        let saved = ScanCheckpoint::from_storage(
            r.last_indexer_l1_block,
            r.last_indexer_l1_hash,
            r.required_l1_block,
            r.required_l1_hash,
        )?;
        if saved.block.height < first {
            ensure!(!repair.rebuild, "A rebuild must include the bootstrap block");
            self.check_position(saved).await?;
        }
        self.check_opening(first, repair.rebuild).await?;
        Ok(saved)
    }

    async fn check_opening(&mut self, first: u32, rebuild: bool) -> anyhow::Result<()> {
        let mismatch = sqlx::query_scalar!(
            r#"WITH retained AS (
                   SELECT DISTINCT ON (role) role, address, tx_hash, l1_block_number FROM via_wallets
                   WHERE NOT $2 AND l1_block_number < $1 ORDER BY role, l1_block_number DESC, id DESC
               ), seed AS (
                   SELECT * FROM via_history_rebuild.via_wallets WHERE l1_block_number < $1
               )
               SELECT EXISTS(SELECT 1 FROM retained a FULL JOIN seed b USING (role, address, tx_hash, l1_block_number)
                             WHERE a.role IS NULL OR b.role IS NULL)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.deposits WHERE block_number < $1)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.withdrawals WHERE block_number < $1)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.history_blocks WHERE height < $1)
                   OR (NOT $2 AND EXISTS (
                       SELECT 1 FROM via_history_rebuild.history_blocks h
                       WHERE height = $1 AND NOT EXISTS (
                           SELECT 1 FROM history_blocks WHERE height = $1 - 1 AND hash = h.parent_hash
                       )
                   )) AS "mismatch!""#,
            i64::from(first), rebuild
        )
        .instrument("check_replay_opening")
        .fetch_one(self.storage)
        .await?;
        ensure!(
            !mismatch,
            "History replay opening does not match the retained branch. Preserve both copies."
        );
        Ok(())
    }

    pub async fn check_bootstrap(&mut self, txid: &str) -> anyhow::Result<()> {
        let matches = sqlx::query_scalar!(
            "SELECT bool_and(tx_hash = lower($1)) FROM via_wallets
             WHERE l1_block_number = (SELECT min(height) FROM history_blocks)",
            txid
        )
        .instrument("check_history_bootstrap")
        .fetch_one(self.storage)
        .await?;
        ensure!(
            matches == Some(true),
            "History bootstrap transaction changed. Preserve history and reconcile."
        );
        Ok(())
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
