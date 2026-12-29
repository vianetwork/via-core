use anyhow::ensure;
use zksync_db_connection::instrument::InstrumentExt;
use zksync_types::btc_block::ScanCheckpoint;

use super::ViaIndexerDal;

impl ViaIndexerDal<'_, '_> {
    /// Archive everything decided after `anchor` and continue from there.
    /// Scan the replacement in the same transaction, so readers never see a shorter history.
    pub async fn rewind(
        &mut self,
        module: &str,
        saved: ScanCheckpoint,
        anchor: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "Rewinding requires the scan transaction");
        let height = i64::from(anchor.block.height);
        let repair = sqlx::query_scalar!(
            "WITH repair AS (
                 INSERT INTO history_repairs (replaced_height, replaced_hash, anchor_height)
                 VALUES ($2, $3, $1) RETURNING id
             ), d AS (DELETE FROM deposits WHERE block_number > $1 RETURNING *),
                w AS (DELETE FROM withdrawals WHERE block_number > $1 RETURNING *),
                v AS (DELETE FROM via_wallets WHERE l1_block_number > $1 RETURNING *),
                b AS (DELETE FROM history_blocks WHERE height > $1 RETURNING *),
                payments AS (INSERT INTO archived_deposits SELECT repair.id, d.* FROM repair, d),
                payouts AS (INSERT INTO archived_withdrawals SELECT repair.id, w.* FROM repair, w),
                wallets AS (INSERT INTO archived_wallets SELECT repair.id, v.* FROM repair, v),
                blocks AS (INSERT INTO archived_blocks SELECT repair.id, b.* FROM repair, b)
             SELECT id FROM repair",
            height,
            i64::from(saved.block.height),
            saved.block.hash.to_string(),
        )
        .instrument("archive_replaced_history")
        .fetch_one(self.storage)
        .await?;
        // A retained approval can depend on headers the reader has yet to process.
        sqlx::query!(
            "INSERT INTO history_blocks (height, hash, parent_hash)
             SELECT height, hash, parent_hash FROM archived_blocks WHERE repair_id = $1 AND height <= $2",
            repair,
            i64::from(anchor.through().height),
        )
        .instrument("keep_wallet_dependency")
        .execute(self.storage)
        .await?;
        self.advance_checkpoint(module, anchor, &Default::default()).await?;
        Ok(())
    }
}
