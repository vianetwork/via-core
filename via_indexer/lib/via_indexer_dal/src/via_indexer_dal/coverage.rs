use anyhow::ensure;
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::ScanCheckpoint;

use super::{ancestry::hash_bytes, ViaIndexerDal};

impl ViaIndexerDal<'_, '_> {
    /// Compare every payment and wallet with the ledger written when its block was scanned.
    /// Without a checkpoint, the store must be empty.
    pub async fn check_history(&mut self, saved: Option<ScanCheckpoint>) -> anyhow::Result<()> {
        let row = sqlx::query!(
            r#"
            WITH coverage AS (
                SELECT max(a.height) AS newest, coalesce(bool_or(
                    (coalesce(a.deposits, 0), coalesce(a.withdrawals, 0), coalesce(a.wallets, 0),
                     CASE WHEN e.required_height IS NULL THEN a.effect_hash ELSE
                         sha256(int8send(e.height) || int8send(e.required_height) || e.required_hash || coalesce(a.effect_hash, ''::bytea))
                     END) IS DISTINCT FROM (e.deposits, e.withdrawals, e.wallets, e.effect_hash)
                ), FALSE) AS mismatch
                FROM history_effects a
                FULL JOIN (
                    SELECT * FROM history_blocks
                    WHERE deposits > 0 OR withdrawals > 0 OR wallets > 0 OR effect_hash IS NOT NULL OR required_height IS NOT NULL
                ) e USING (height)
            ), path AS (
                SELECT *, lag(hash) OVER (ORDER BY height ROWS UNBOUNDED PRECEDING) AS prev FROM history_blocks
            )
            SELECT
                -- A finished repair can survive a restore that lost every active row.
                (EXISTS(SELECT 1 FROM indexer_metadata) OR EXISTS(SELECT 1 FROM history_repairs)) AS "metadata!",
                EXISTS(SELECT 1 FROM via_wallets WHERE l1_block_number <= 0) AS "undated!",
                (SELECT newest FROM coverage) AS newest,
                (SELECT mismatch FROM coverage) AS "mismatch!",
                count(*) AS "headers!", min(height) AS first, max(height) AS last,
                max(height) FILTER (WHERE deposits IS NOT NULL) AS scanned,
                count(deposits) AS "processed!",
                count(*) FILTER (WHERE parent_hash <> prev) > 0 OR
                EXISTS(SELECT 1 FROM history_blocks b
                       WHERE b.required_height IS NOT NULL AND (b.deposits IS NULL OR NOT EXISTS (
                           SELECT 1 FROM history_blocks r
                           WHERE (r.height, r.hash) = (b.required_height, b.required_hash)
                       ))) AS "broken!"
            FROM path
            "#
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
            return Ok(());
        };
        let height = i64::from(saved.block.height);
        let complete = !row.broken
            && !row.mismatch
            && row.first.is_some_and(|first| {
                row.processed == height - first + 1
                    && row.headers == i64::from(saved.through().height) - first + 1
            })
            && row.scanned == Some(height)
            && row.last == Some(saved.through().height.into())
            && row.newest.map_or(true, |newest| newest <= height);
        ensure!(complete, "Payment history differs from its stored blocks. History preserved.");
        self.check_position(saved).await
    }

    async fn check_position(&mut self, saved: ScanCheckpoint) -> anyhow::Result<()> {
        let found = sqlx::query!(
            "SELECT height FROM history_blocks
             WHERE height = $1 AND hash = $2 AND deposits IS NOT NULL
               AND (required_height, required_hash) IS NOT DISTINCT FROM ($3::bigint, $4::bytea)
               AND ($3 IS NULL OR EXISTS (SELECT 1 FROM history_blocks WHERE height = $3 AND hash = $4))",
            i64::from(saved.block.height), hash_bytes(&saved.block),
            saved.required.map(|b| i64::from(b.height)), saved.required.as_ref().map(hash_bytes)
        )
        .instrument("check_history_position")
        .fetch_optional(self.storage)
        .await?;
        ensure!(
            found.is_some(),
            "Saved Bitcoin position differs from the stored path. History preserved."
        );
        Ok(())
    }

    pub async fn check_bootstrap(&mut self, txid: &str, height: u32) -> anyhow::Result<()> {
        let matches = sqlx::query_scalar!(
            "SELECT bool_and(tx_hash = lower($1)) FROM via_wallets
             WHERE l1_block_number = $2 AND $2 = (SELECT min(height) FROM history_blocks)",
            txid,
            i64::from(height)
        )
        .instrument("check_history_bootstrap")
        .fetch_one(self.storage)
        .await?;
        ensure!(matches == Some(true), "History bootstrap transaction changed. History preserved.");
        Ok(())
    }
}
