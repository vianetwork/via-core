/// Each store checks these queries against its own SQLx schema.
/// The detectors decide independently which records to change.
#[macro_export]
macro_rules! bitcoin_header_queries {
    ($role:ty) => {
        pub struct ViaL1BlockDal<'c, 'a> {
            pub(crate) storage: &'c mut $crate::connection::Connection<'a, $role>,
        }

        impl ViaL1BlockDal<'_, '_> {
            pub async fn insert_l1_block(
                &mut self,
                number: i64,
                hash: String,
            ) -> $crate::error::DalResult<()> {
                sqlx::query!(
                    r#"
            INSERT INTO
            via_l1_blocks (number, hash)
            VALUES
            ($1, $2)
            ON CONFLICT (number) DO NOTHING
            "#,
                    number,
                    hash
                )
                .instrument("insert_l1_block")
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

            // A mismatch at the edge of the search window can hide a deeper fork.
            // Require a retained header within the limit and let Bitcoin confirm its hash before deletion.
            pub async fn recovery_boundary(
                &mut self,
                keep: i64,
                window: i64,
            ) -> anyhow::Result<zksync_types::btc_block::ScanCheckpoint> {
                use anyhow::Context as _;

                let (tip, _) = self.get_last_l1_block().await?.context("Missing Bitcoin detector tip")?;
                anyhow::ensure!(tip > keep, "Bitcoin recovery marker is above detector tip {tip}");
                // In a sparse store the last header that will survive may be below the marker's parent.
                let (height, hash) = self.list_l1_blocks((tip - window).max(1), window + 1).await?
                    .into_iter().rfind(|row| row.0 <= keep)
                    .with_context(|| format!("No retained Bitcoin header within {window} blocks of {tip}"))?;
                zksync_types::btc_block::ScanCheckpoint::from_storage(height, Some(hash), None, None)
            }

            pub async fn delete_l1_blocks(
                &mut self,
                l1_block_number: i64,
            ) -> $crate::error::DalResult<()> {
                sqlx::query!(
                    r#"
            DELETE FROM via_l1_blocks
            WHERE
                number > $1
            "#,
                    l1_block_number
                )
                .instrument("delete_l1_blocks")
                .report_latency()
                .execute(self.storage)
                .await?;

                Ok(())
            }

            pub async fn delete_l1_reorg(
                &mut self,
                l1_block_number: i64,
            ) -> $crate::error::DalResult<()> {
                sqlx::query!(
                    r#"
            DELETE FROM via_l1_reorg
            WHERE
                l1_block_number > $1
            "#,
                    l1_block_number
                )
                .instrument("delete_l1_reorg")
                .report_latency()
                .execute(self.storage)
                .await?;

                Ok(())
            }

            // Reuse the locked rows for both locating blocks and checking the scan before commit.
            pub async fn scan_headers(
                &mut self,
                height: u32,
                end: u32,
            ) -> anyhow::Result<Option<(u32, Vec<(i64, String)>)>> {
                use anyhow::Context as _;

                let Some(tip) = self.get_last_l1_block().await? else {
                    return Ok(None);
                };
                let limit = u32::try_from(tip.0).context("Invalid detector height")?;
                let count = end.min(limit).saturating_sub(height);
                let rows = if count == 0 {
                    Vec::new()
                } else if limit == height + 1 {
                    vec![tip]
                } else {
                    self.list_l1_blocks(i64::from(height) + 1, count.into())
                        .await?
                };
                Ok(Some((limit, rows)))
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

            pub async fn insert_reorg_metadata(
                &mut self,
                l1_block_number: i64,
                l1_batch_number: i64,
            ) -> $crate::error::DalResult<()> {
                sqlx::query!(
                    r#"
            INSERT INTO
            via_l1_reorg (l1_block_number, l1_batch_number)
            VALUES
            ($1, $2)
            ON CONFLICT (l1_block_number) DO NOTHING
            "#,
                    l1_block_number,
                    l1_batch_number,
                )
                .instrument("insert_reorg_metadata")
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
