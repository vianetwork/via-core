use zksync_db_connection::{error::DalResult, instrument::InstrumentExt};

use super::ViaIndexerDal;
use crate::models::{deposit::Deposit, withdraw::Withdrawal};

impl ViaIndexerDal<'_, '_> {
    pub async fn insert_deposit(&mut self, deposit: Deposit) -> DalResult<bool> {
        let result = sqlx::query!(
            "INSERT INTO deposits (
                priority_id, tx_id, block_number, sender, receiver, value, calldata, canonical_tx_hash, created_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (tx_id) DO NOTHING",
            deposit.priority_id,
            deposit.tx_id,
            i64::from(deposit.block_number),
            deposit.sender,
            deposit.receiver,
            deposit.value,
            deposit.calldata,
            deposit.canonical_tx_hash,
            deposit.block_timestamp as i64,
        )
        .instrument("insert_deposit")
        .execute(self.storage)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn insert_withdraw(&mut self, withdrawal: Withdrawal) -> DalResult<bool> {
        let result = sqlx::query(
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
        Ok(result.rows_affected() == 1)
    }
}
