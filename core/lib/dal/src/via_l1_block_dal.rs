use zksync_db_connection::{error::DalResult, instrument::InstrumentExt};

zksync_db_connection::bitcoin_header_queries!(crate::Core);

impl ViaL1BlockDal<'_, '_> {
    /// Return the earliest affected batch, or the detector's zero marker for unbatched execution.
    /// External sync can persist a miniblock before its batch and omit a deposit's Bitcoin height.
    pub async fn list_l1_batches_with_priority_txs(
        &mut self,
        l1_block_number: i32,
    ) -> DalResult<Option<i64>> {
        // The index groups unknown heights at zero.
        // Check the raw height too so a missing height without a priority ID cannot match a cutoff of zero.
        let rows = sqlx::query!(
            r#"
            WITH executed AS NOT MATERIALIZED (
                SELECT l1_batch_number, l1_block_number, priority_op_id, GREATEST(l1_block_number, 0) AS height
                FROM transactions
                WHERE is_priority AND (miniblock_number IS NOT NULL OR l1_batch_number IS NOT NULL)
            )
            SELECT CASE WHEN COUNT(*) > 0 THEN COALESCE(MIN(l1_batch_number), 0) END AS l1_batch_number
            FROM (
                SELECT l1_batch_number FROM executed WHERE height >= $1 AND l1_block_number >= $1
                UNION ALL
                (SELECT l1_batch_number FROM executed WHERE height = 0 AND priority_op_id IS NOT NULL
                 ORDER BY l1_batch_number LIMIT 1)
            ) affected
            "#,
            l1_block_number,
        )
        .instrument("list_l1_batches_with_priority_txs")
        .report_latency()
        .fetch_one(self.storage)
        .await?;

        Ok(rows.l1_batch_number)
    }
}

#[cfg(test)]
#[tokio::test]
async fn recovery_reports_the_earliest_affected_batch_then_unbatched_execution(
) -> anyhow::Result<()> {
    use crate::{ConnectionPool, Core, CoreDal};

    let pool = ConnectionPool::<Core>::test_pool().await;
    let mut storage = pool.connection().await?;
    sqlx::query(
        r#"
        INSERT INTO transactions (
            hash, is_priority, initiator_address, data, received_at, created_at, updated_at, paymaster, paymaster_input,
            miniblock_number, l1_block_number, l1_batch_number, priority_op_id
        )
        SELECT decode(lpad(to_hex(block), 64, '0'), 'hex'), priority, '', '{}', now(), now(), now(), '', '',
               block, height, batch, id
        FROM (VALUES
            (1, TRUE, NULL, 3, 1),
            (2, TRUE, 44, 8, NULL),
            (3, TRUE, 0, NULL, 3),
            (4, FALSE, 45, 1, NULL),
            (5, TRUE, 0, 1, NULL),
            (6, TRUE, 43, 1, 6)
        ) AS execution(block, priority, height, batch, id)
        "#,
    )
    .execute(storage.conn())
    .await?;

    for (block, expected) in [(1_i64, Some(3)), (2, Some(8)), (3, Some(0)), (4, None)] {
        let found = storage
            .via_l1_block_dal()
            .list_l1_batches_with_priority_txs(44)
            .await?;
        assert_eq!(found, expected);
        sqlx::query("UPDATE transactions SET miniblock_number=NULL, l1_batch_number=NULL WHERE miniblock_number=$1")
            .bind(block)
            .execute(storage.conn())
            .await?;
    }
    Ok(())
}
