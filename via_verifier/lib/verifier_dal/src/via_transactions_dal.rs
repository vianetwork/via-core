use zksync_db_connection::{connection::Connection, error::DalResult, instrument::InstrumentExt};
use zksync_types::H256;

use crate::Verifier;

#[derive(Debug)]
pub struct L1ToL2Transaction {
    pub priority_id: i64,
    pub l1_block_number: i64,
    pub tx_id: H256,
    pub receiver: String,
    pub value: i64,
    pub calldata: Vec<u8>,
    pub canonical_tx_hash: H256,
}

#[derive(Debug)]
pub struct ViaTransactionsDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Verifier>,
}

impl ViaTransactionsDal<'_, '_> {
    pub async fn insert_transaction(&mut self, tx: L1ToL2Transaction) -> DalResult<u64> {
        let L1ToL2Transaction {
            priority_id,
            tx_id,
            receiver,
            value,
            calldata,
            canonical_tx_hash,
            l1_block_number,
        } = tx;
        let result = sqlx::query!(
            r#"
            INSERT INTO
            via_transactions (
                priority_id,
                tx_id,
                receiver,
                value,
                calldata,
                canonical_tx_hash,
                l1_block_number
            )
            VALUES
            ($1, $2, $3, $4, $5, $6, $7)
            ON CONFLICT (tx_id) DO NOTHING
            "#,
            priority_id,
            tx_id.as_bytes(),
            receiver,
            value,
            calldata,
            canonical_tx_hash.as_bytes(),
            l1_block_number,
        )
        .instrument("insert_transaction")
        .execute(self.storage)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn list_transactions_not_processed(&mut self, limit: i64) -> DalResult<Vec<Vec<u8>>> {
        let rows = sqlx::query!(
            r#"
            SELECT
                canonical_tx_hash
            FROM
                via_transactions
            WHERE
                status IS NULL
            ORDER BY
                priority_id ASC
            LIMIT
                $1
            "#,
            limit
        )
        .instrument("list_transactions")
        .fetch_all(self.storage)
        .await?;

        let canonical_tx_hashs: Vec<Vec<u8>> =
            rows.into_iter().map(|row| row.canonical_tx_hash).collect();
        Ok(canonical_tx_hashs)
    }

    pub async fn update_transaction(
        &mut self,
        canonical_tx_hash: &H256,
        status: bool,
        l1_batch_number: i64,
    ) -> DalResult<()> {
        sqlx::query!(
            r#"
            UPDATE via_transactions
            SET
                status = $2,
                l1_batch_number = $3
            WHERE
                canonical_tx_hash = $1
            "#,
            canonical_tx_hash.as_bytes(),
            status,
            l1_batch_number,
        )
        .instrument("update_transaction")
        .fetch_optional(self.storage)
        .await?;

        Ok(())
    }

    pub async fn reset_transactions(&mut self, l1_batch_number: i64) -> DalResult<()> {
        sqlx::query_scalar!(
            r#"
            UPDATE via_transactions SET
                l1_batch_number = NULL,
                status = NULL
            WHERE
                l1_batch_number > $1
            "#,
            l1_batch_number,
        )
        .instrument("reset_transactions")
        .execute(self.storage)
        .await?;

        Ok(())
    }
}
