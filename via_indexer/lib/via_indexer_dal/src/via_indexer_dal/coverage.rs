use anyhow::ensure;
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::ScanCheckpoint;

use super::{IncompleteHistory, Repair, ViaIndexerDal};
use crate::IndexerDal;

impl ViaIndexerDal<'_, '_> {
    pub(super) async fn ensure_no_repair(&mut self) -> anyhow::Result<()> {
        let pending = sqlx::query_scalar!(
            r#"SELECT EXISTS(SELECT 1 FROM history_repairs WHERE published_at IS NULL)
                   OR EXISTS(SELECT 1 FROM indexer_metadata WHERE stopped OR repair_token IS NOT NULL)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.indexer_metadata)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.history_blocks)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.deposits)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.withdrawals)
                   OR EXISTS(SELECT 1 FROM via_history_rebuild.via_wallets) AS "pending!""#
        )
        .instrument("check_pending_repair")
        .fetch_one(self.storage)
        .await?;
        ensure!(!pending, "History repair is pending or incomplete. Preserve both copies.");
        Ok(())
    }

    pub async fn rebuild_target(
        &mut self,
        saved: Option<ScanCheckpoint>,
    ) -> anyhow::Result<Option<u32>> {
        self.ensure_no_repair().await?;
        self.coverage_gap(saved, None).await
    }

    /// A fork may replace a suffix only if the untouched history still matches its evidence.
    /// An independent rebuild compares the original rows directly instead.
    pub async fn check_original(&mut self, repair: &Repair) -> anyhow::Result<()> {
        if !repair.rebuild {
            ensure!(
                self.coverage_gap(Some(repair.original), None).await?.is_none(),
                IncompleteHistory("Stopped history is incomplete or changed before replay")
            );
        }
        Ok(())
    }

    /// Use the same audit for both schemas and restore the caller's search path with the savepoint.
    pub async fn check_replay(
        &mut self,
        repair: &Repair,
        saved: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        let mut copy = self.storage.start_transaction().await?;
        let mut dal = copy.via_indexer_dal();
        dal.use_rebuild().await?;
        ensure!(
            dal.coverage_gap(Some(saved), repair.replay_from).await?.is_none(),
            IncompleteHistory("Payment history replay is incomplete or changed")
        );
        copy.rollback().await?;
        Ok(())
    }

    /// Only a fork's opening wallets predate the first replayed block.
    /// They are checked against the retained branch in replay_position.
    async fn coverage_gap(
        &mut self,
        saved: Option<ScanCheckpoint>,
        replay_from: Option<u32>,
    ) -> anyhow::Result<Option<u32>> {
        let row = sqlx::query!(
            r#"
            WITH actual AS (
                SELECT * FROM history_effects WHERE height >= $1
            ), expected AS (
                SELECT height, deposits, withdrawals, wallets, required_height, required_hash, effect_hash
                FROM history_blocks
                WHERE deposits > 0 OR withdrawals > 0 OR wallets > 0 OR effect_hash IS NOT NULL OR required_height IS NOT NULL
            ), coverage AS (
                SELECT max(a.height) AS newest, coalesce(bool_or(
                    (coalesce(a.deposits, 0), coalesce(a.withdrawals, 0), coalesce(a.wallets, 0),
                     CASE WHEN e.required_height IS NULL THEN a.effect_hash ELSE
                         sha256(int8send(e.height) || int8send(e.required_height) || e.required_hash || coalesce(a.effect_hash, ''::bytea))
                     END) IS DISTINCT FROM (e.deposits, e.withdrawals, e.wallets, e.effect_hash)
                ), FALSE) AS mismatch
                FROM actual a FULL JOIN expected e USING (height)
            ), path AS (
                SELECT *, lag(hash) OVER (ORDER BY height) AS prev FROM history_blocks
            )
            SELECT
                -- A completed repair can survive a restore that lost every active row.
                (EXISTS(SELECT 1 FROM indexer_metadata) OR EXISTS(SELECT 1 FROM public.history_repairs)) AS "metadata!",
                EXISTS(SELECT 1 FROM via_wallets WHERE l1_block_number <= 0) AS "undated!",
                (SELECT newest FROM coverage) AS newest,
                (SELECT mismatch FROM coverage) AS "mismatch!",
                count(*) AS "headers!", min(height) AS first, max(height) AS last,
                max(height) FILTER (WHERE deposits IS NOT NULL) AS scanned,
                count(deposits) AS "processed!",
                coalesce(bool_or(prev IS NOT NULL AND parent_hash <> prev), FALSE) AS "broken!",
                EXISTS(SELECT 1 FROM history_blocks b
                       WHERE b.required_height IS NOT NULL AND (b.deposits IS NULL OR NOT EXISTS (
                           SELECT 1 FROM history_blocks r
                           WHERE (r.height, r.hash) = (b.required_height, b.required_hash)
                       ))) AS "missing_dependency!"
            FROM path
            "#,
            replay_from.map(i64::from).unwrap_or(i64::MIN)
        )
        .instrument("history_coverage")
        .fetch_one(self.storage)
        .await?;
        ensure!(
            !row.undated,
            "Undated wallet in via_wallets. History preserved. Enabling restart_indexing deletes history."
        );
        let Some(saved) = saved else {
            ensure!(
                !row.metadata && row.headers == 0 && row.newest.is_none(),
                "Missing or zero history checkpoint. History preserved."
            );
            return Ok(None);
        };
        let height = i64::from(saved.block.height);
        let through = i64::from(saved.through().height);
        ensure!(
            !row.broken && !row.missing_dependency,
            IncompleteHistory("Missing or disconnected Bitcoin ancestry")
        );
        if let Some(first) = replay_from.map(i64::from) {
            ensure!(
                row.headers == through - first + 1
                    && (row.headers == 0
                        || (row.first == Some(first) && row.last == Some(through))),
                IncompleteHistory("Missing or disconnected replay ancestry")
            );
            if height == first - 1 {
                ensure!(
                    row.processed == 0 && row.newest.is_none() && !row.mismatch,
                    IncompleteHistory("Unexpected effects before the first replayed block")
                );
                if let Some(required) = saved.required {
                    let path = self.stored_path(required, 0).await?;
                    ensure!(
                        path.first().is_some_and(|(_, hash, _)| *hash == required.hash),
                        IncompleteHistory("Replay opening lost its wallet dependency")
                    );
                }
                return Ok(None);
            }
        }
        let (Some(first), Some(last)) = (row.first, row.last) else {
            // A hashed checkpoint from before the ledger needs an independent comparison.
            return Ok(Some(height.max(row.newest.unwrap_or_default()).try_into()?));
        };
        ensure!(
            row.headers == last - first + 1,
            IncompleteHistory("Missing or disconnected Bitcoin ancestry")
        );
        let target =
            height.max(row.newest.unwrap_or_default()).max(row.scanned.unwrap_or_default());
        if target != height
            || row.scanned != Some(height)
            || row.processed != height - first + 1
            || last != through
            || row.mismatch
        {
            return Ok(Some(target.try_into()?));
        }
        self.check_position(saved).await?;
        Ok(None)
    }
}
