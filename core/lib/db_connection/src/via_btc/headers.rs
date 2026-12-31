/// Each store checks these queries against its own SQLx schema.
/// Only the reader of that store writes them.
#[macro_export]
macro_rules! bitcoin_header_queries {
    ($role:ty) => {
        pub struct ViaL1BlockDal<'c, 'a> {
            pub(crate) storage: &'c mut $crate::connection::Connection<'a, $role>,
        }

        impl ViaL1BlockDal<'_, '_> {
            /// A release that also stored unread blocks may have left one that Bitcoin replaced since.
            pub async fn save_l1_blocks(
                &mut self,
                blocks: &[zksync_types::btc_block::BitcoinBlock],
            ) -> $crate::error::DalResult<()> {
                let (heights, hashes): (Vec<i64>, Vec<String>) =
                    blocks.iter().map(|b| (i64::from(b.height), b.hash.to_string())).unzip();
                sqlx::query!(
                    r#"
            INSERT INTO via_l1_blocks (number, hash)
            SELECT * FROM UNNEST($1::BIGINT[], $2::VARCHAR[])
            ON CONFLICT (number) DO UPDATE SET hash = excluded.hash
            "#,
                    &heights,
                    &hashes as &[String],
                )
                .instrument("save_l1_blocks")
                .report_latency()
                .execute(self.storage)
                .await?;

                Ok(())
            }

            pub async fn get_last_l1_block(
                &mut self,
            ) -> $crate::error::DalResult<Option<(i64, String)>> {
                let record = sqlx::query!(
                    r#"
            SELECT
                number,
                hash
            FROM
                via_l1_blocks
            ORDER BY
                number DESC
            LIMIT
                1
            "#
                )
                .instrument("get_last_l1_block")
                .report_latency()
                .fetch_optional(self.storage)
                .await?;

                Ok(record.map(|r| (r.number, r.hash)))
            }

            pub async fn list_l1_blocks(
                &mut self,
                block_height: i64,
                limit: i64,
            ) -> $crate::error::DalResult<Vec<(i64, String)>> {
                let rows = sqlx::query!(
                    r#"
            SELECT
                number,
                hash
            FROM
                via_l1_blocks
            WHERE
                number >= $1
            ORDER BY
                number ASC
            LIMIT
                $2
            "#,
                    block_height,
                    limit,
                )
                .instrument("list_l1_blocks")
                .report_latency()
                .fetch_all(self.storage)
                .await?;

                Ok(rows.into_iter().map(|row| (row.number, row.hash)).collect())
            }

            // Batch zero has a single row. Keep the earliest affected height.
            pub async fn record_stop(&mut self, height: u32) -> $crate::error::DalResult<()> {
                sqlx::query!(
                    r#"INSERT INTO via_l1_reorg (l1_block_number, l1_batch_number) VALUES ($1, 0)
                   ON CONFLICT (l1_batch_number) DO UPDATE SET l1_block_number = EXCLUDED.l1_block_number
                   WHERE via_l1_reorg.l1_block_number > EXCLUDED.l1_block_number"#,
                    i64::from(height),
                )
                .instrument("record_stop")
                .report_latency()
                .execute(self.storage)
                .await?;

                Ok(())
            }

            pub async fn has_reorg_in_progress(
                &mut self,
            ) -> $crate::error::DalResult<Option<(i64, i64)>> {
                let record = sqlx::query!(
                    r#"
            SELECT
                l1_block_number,
                l1_batch_number
            FROM
                via_l1_reorg
            ORDER BY
                l1_block_number ASC
            LIMIT
                1
            "#
                )
                .instrument("has_reorg_in_progress")
                .report_latency()
                .fetch_optional(self.storage)
                .await?;

                Ok(record.map(|row| (row.l1_block_number, row.l1_batch_number)))
            }
        }
    };
}
