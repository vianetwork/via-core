use zksync_db_connection::{connection::Connection, error::DalResult, instrument::InstrumentExt};

use crate::{
    models::{deposit::Deposit, withdraw::Withdrawal},
    Indexer,
};

#[derive(Debug)]
pub struct ViaTransactionsDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Indexer>,
}

impl ViaTransactionsDal<'_, '_> {
    pub async fn insert_deposit_many(&mut self, deposits: Vec<Deposit>) -> DalResult<()> {
        if deposits.is_empty() {
            return Ok(());
        }
        let mut transaction = self.storage.start_transaction().await?;

        for deposit in deposits {
            sqlx::query!(
                r#"
                INSERT INTO
                deposits (
                    priority_id,
                    tx_id,
                    bitcoin_txid,
                    block_number,
                    sender,
                    receiver,
                    value,
                    calldata,
                    canonical_tx_hash,
                    created_at
                )
                VALUES
                ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                ON CONFLICT (tx_id) DO NOTHING
                "#,
                deposit.priority_id,
                deposit.tx_id,
                deposit.bitcoin_txid,
                i64::from(deposit.block_number),
                deposit.sender,
                deposit.receiver,
                deposit.value,
                deposit.calldata,
                deposit.canonical_tx_hash,
                deposit.block_timestamp as i64,
            )
            .instrument("insert_deposit")
            .execute(&mut transaction)
            .await?;
        }

        transaction.commit().await?;

        Ok(())
    }

    pub async fn deposit_exists(&mut self, tx_id: &[u8]) -> DalResult<bool> {
        let exists = sqlx::query_scalar!(
            r#"
                SELECT EXISTS(
                    SELECT 1 FROM deposits WHERE tx_id = $1
                )
                "#,
            tx_id,
        )
        .instrument("deposit_exists")
        .fetch_one(self.storage)
        .await?
        .unwrap_or(false);

        Ok(exists)
    }

    /// Deposits stored before `bitcoin_txid` was recorded, as `(block_number, tx_id)`.
    pub async fn deposits_without_bitcoin_txid(&mut self) -> DalResult<Vec<(i64, Vec<u8>)>> {
        let rows = sqlx::query!(
            r#"
            SELECT block_number, tx_id FROM deposits WHERE bitcoin_txid IS NULL ORDER BY block_number
            "#
        )
        .instrument("deposits_without_bitcoin_txid")
        .fetch_all(self.storage)
        .await?;

        Ok(rows.into_iter().map(|row| (row.block_number, row.tx_id)).collect())
    }

    pub async fn set_deposit_origin(
        &mut self,
        tx_id: &[u8],
        sender: &str,
        bitcoin_txid: &[u8],
    ) -> DalResult<()> {
        sqlx::query!(
            r#"
            UPDATE deposits SET sender = $2, bitcoin_txid = $3
            WHERE tx_id = $1 AND bitcoin_txid IS NULL
            "#,
            tx_id,
            sender,
            bitcoin_txid,
        )
        .instrument("set_deposit_origin")
        .execute(self.storage)
        .await?;

        Ok(())
    }

    async fn delete_all_deposits(&mut self, block_number: i64) -> DalResult<()> {
        sqlx::query!(
            r#"
            DELETE FROM deposits WHERE block_number >= $1
            "#,
            block_number
        )
        .instrument("delete_deposits")
        .execute(self.storage)
        .await?;

        Ok(())
    }

    pub async fn get_last_priority_id(&mut self) -> DalResult<i64> {
        let priority_id = sqlx::query_scalar!(
            r#"
            SELECT COUNT(priority_id) as priority_id FROM deposits;
            "#
        )
        .instrument("get_last_priority_id")
        .fetch_one(self.storage)
        .await?;

        Ok(priority_id.unwrap_or(0))
    }

    pub async fn insert_withdraw(&mut self, withdrawal: Withdrawal) -> DalResult<()> {
        sqlx::query(
            r#"
            INSERT INTO withdrawals (
                id, tx_id, vout, l2_tx_log_index, receiver, value, timestamp, block_number
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (tx_id, vout) DO NOTHING
            "#,
        )
        .bind(withdrawal.id)
        .bind(withdrawal.tx_id)
        .bind(i64::from(withdrawal.vout))
        .bind(withdrawal.l2_tx_log_index)
        .bind(withdrawal.receiver)
        .bind(withdrawal.value)
        .bind(withdrawal.timestamp)
        .bind(withdrawal.block_number)
        .instrument("insert_withdrawal")
        .execute(self.storage)
        .await?;

        Ok(())
    }

    async fn delete_all_withdrawals(&mut self, block_number: i64) -> DalResult<()> {
        sqlx::query!(
            r#"
            DELETE FROM withdrawals WHERE block_number >= $1
            "#,
            block_number
        )
        .instrument("delete_withdrawals")
        .execute(self.storage)
        .await?;

        Ok(())
    }

    pub async fn delete_transactions(&mut self, block_number: i64) -> DalResult<()> {
        self.delete_all_deposits(block_number).await?;
        self.delete_all_withdrawals(block_number).await?;
        Ok(())
    }
}
