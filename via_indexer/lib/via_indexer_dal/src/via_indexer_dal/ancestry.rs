use anyhow::{ensure, Context};
use bitcoin::{hashes::Hash, BlockHash};
use zksync_db_connection::{error::SqlxContext, instrument::InstrumentExt};
use zksync_types::btc_block::{BitcoinBlock, ScanCheckpoint};

use super::ViaIndexerDal;

#[derive(Clone, Copy, Default)]
pub struct PaymentCounts {
    pub deposits: i32,
    pub withdrawals: i32,
}

pub(super) fn hash_bytes(block: &BitcoinBlock) -> &[u8] {
    block.hash.as_byte_array()
}

impl ViaIndexerDal<'_, '_> {
    /// Store the processed blocks and any extension past the previous evidence.
    /// The intervening links have already been proved and stored.
    pub async fn record_path(
        &mut self,
        opening: ScanCheckpoint,
        next: ScanCheckpoint,
        blocks: &[BitcoinBlock],
        payments: &[PaymentCounts],
    ) -> anyhow::Result<()> {
        ensure!(self.storage.in_transaction(), "History requires the scan transaction");
        let prior = opening.through();
        let end = next.block.height;
        let tail = end.max(prior.height);
        ensure!(
            !payments.is_empty()
                && blocks.get(payments.len() - 1) == Some(&next.block)
                && next.through().height >= tail
                && (blocks.last() == Some(&next.through())
                    || (blocks.len() == payments.len() && next.through() == prior)),
            "Incomplete verified history path"
        );
        // A verified extension can be much longer than the scan, so bound the bind buffers.
        let mut previous = &opening.block;
        let mut payments = payments.iter();
        for page in blocks.chunks(1024) {
            let before_page = hash_bytes(previous);
            let mut heights = Vec::with_capacity(page.len());
            let mut hashes = Vec::with_capacity(page.len());
            for block in page {
                let height = if previous.height == end { tail } else { previous.height };
                ensure!(height.checked_add(1) == Some(block.height), "History path has a gap");
                heights.push(i64::from(block.height));
                hashes.push(block.hash.as_byte_array());
                previous = block;
            }
            // PostgreSQL pads the shorter payment arrays with NULL for verified but unread blocks.
            let (deposits, withdrawals): (Vec<_>, Vec<_>) = payments
                .by_ref()
                .take(page.len())
                .map(|counts| (counts.deposits, counts.withdrawals))
                .unzip();
            // The first block after a gap must point to the last block of the prior proof.
            // Only the last processed block can add wallet rows or a new dependency.
            // Bind even a decision with no payments to both heights and its later block hash.
            let result = sqlx::query!(
                r#"
            WITH blocks AS (
                SELECT *,
                       CASE WHEN h = $6 THEN $7::bigint WHEN h < $6 AND h < $9 THEN $9 END AS required_height,
                       CASE WHEN h = $6 THEN $8::bytea WHEN h < $6 AND h < $9 THEN $10::bytea END AS required_hash
                FROM unnest($1::bigint[], $2::bytea[], array_prepend($3::bytea, trim_array($2::bytea[], 1)),
                            $4::integer[], $5::integer[])
                    AS b(h, hash, parent, deposits, withdrawals)
            )
            INSERT INTO history_blocks AS old
                (height, hash, parent_hash, deposits, withdrawals, wallets, required_height, required_hash, effect_hash)
            SELECT h, hash, CASE WHEN $9 > $6 AND h = $9 + 1 THEN $10 ELSE parent END,
                   b.deposits, b.withdrawals,
                   CASE WHEN h <= $6 THEN coalesce(e.wallets, 0)::int END,
                   required_height, required_hash,
                   CASE WHEN required_height IS NULL THEN e.effect_hash ELSE
                       sha256(int8send(h) || int8send(required_height) || required_hash || coalesce(e.effect_hash, ''::bytea))
                   END
            FROM blocks b
            LEFT JOIN history_effects e ON e.height = h AND e.height BETWEEN ($1)[1] AND $6
            WHERE h > $6 OR (b.deposits = coalesce(e.deposits, 0)
                         AND b.withdrawals = coalesce(e.withdrawals, 0)
                         AND (h = $6 OR coalesce(e.wallets, 0) = 0))
            ON CONFLICT (height) DO UPDATE SET
                deposits = EXCLUDED.deposits, withdrawals = EXCLUDED.withdrawals, wallets = EXCLUDED.wallets,
                required_height = EXCLUDED.required_height, required_hash = EXCLUDED.required_hash,
                effect_hash = EXCLUDED.effect_hash
            WHERE old.hash = EXCLUDED.hash AND old.parent_hash = EXCLUDED.parent_hash
              AND old.deposits IS NULL
            "#,
                &heights, &hashes as &[&[u8; 32]], before_page,
                &deposits, &withdrawals, i64::from(end),
                next.required.map(|b| i64::from(b.height)), next.required.as_ref().map(hash_bytes),
                i64::from(prior.height), hash_bytes(&prior)
            )
            .instrument("record_history_path")
            .execute(self.storage)
            .await?;
            ensure!(
                result.rows_affected() == page.len() as u64,
                "Stored Bitcoin path conflicts with verified history"
            );
        }
        Ok(())
    }

    pub async fn stored_path(
        &mut self,
        tip: BitcoinBlock,
        limit: u32,
    ) -> anyhow::Result<Vec<(u32, BlockHash, BlockHash)>> {
        sqlx::query!(
            r#"SELECT height, hash AS "hash: [u8; 32]", parent_hash AS "parent_hash: [u8; 32]"
               FROM history_blocks WHERE height BETWEEN $1 AND $2 ORDER BY height DESC"#,
            i64::from(tip.height.saturating_sub(limit)),
            i64::from(tip.height)
        )
        .try_map(|row| {
            Ok((
                u32::try_from(row.height).decode_column("height")?,
                BlockHash::from_byte_array(row.hash),
                BlockHash::from_byte_array(row.parent_hash),
            ))
        })
        .instrument("history_ancestry")
        .fetch_all(self.storage)
        .await
        .map_err(Into::into)
    }

    /// Keep a position only if the entire decision at that height survives.
    pub async fn replay_anchor(&mut self, fork: BitcoinBlock) -> anyhow::Result<ScanCheckpoint> {
        let row = sqlx::query!(
            r#"SELECT height, hash AS "hash: [u8; 32]", required_height, required_hash AS "required_hash: [u8; 32]"
               FROM history_blocks
               WHERE height <= $1 AND deposits IS NOT NULL AND height < COALESCE(
                   (SELECT min(height) FROM history_blocks WHERE required_height > $1), $1 + 1
               ) ORDER BY height DESC LIMIT 1"#,
            i64::from(fork.height)
        )
        .instrument("history_replay_anchor")
        .fetch_optional(self.storage)
        .await?
        .context("No retained history before the first affected wallet decision")?;
        let block = |(height, hash): (i64, _)| -> anyhow::Result<_> {
            Ok(BitcoinBlock { height: height.try_into()?, hash: BlockHash::from_byte_array(hash) })
        };
        Ok(ScanCheckpoint {
            block: block((row.height, row.hash))?,
            required: row.required_height.zip(row.required_hash).map(block).transpose()?,
        })
    }
}
