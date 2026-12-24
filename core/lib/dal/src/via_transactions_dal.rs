use std::collections::HashSet;

use sqlx::types::chrono::NaiveDateTime;
use zksync_db_connection::{connection::Connection, error::DalResult, instrument::InstrumentExt};
use zksync_types::{l1::L1Tx, u256_to_big_decimal, Address, L1BlockNumber, H256};

use crate::Core;

#[derive(Debug)]
pub struct ViaTransactionsDal<'c, 'a> {
    pub(crate) storage: &'c mut Connection<'a, Core>,
}

impl ViaTransactionsDal<'_, '_> {
    /// Duplicate L2 hashes skip insertion. Replay checks use the normalized Bitcoin transaction ID.
    /// Adapted from ZKsync Era's L1 insert (store that ID in `signature` so later scans recognize the deposit).
    /// https://github.com/matter-labs/zksync-era/blob/a87358a877e076ab0f8c630456d03fa0227c34b8/core/lib/dal/src/transactions_dal.rs#L56-L161
    pub async fn insert_transaction_l1(
        &mut self,
        tx: &L1Tx,
        l1_block_number: L1BlockNumber,
        tx_id: H256,
    ) -> DalResult<()> {
        let contract_address = tx.execute.contract_address.unwrap_or_default().0.to_vec();

        let tx_hash = tx.hash();
        let tx_hash_bytes = tx_hash.as_bytes();
        let json_data = serde_json::to_value(&tx.execute)
            .unwrap_or_else(|_| panic!("cannot serialize tx {:?} to json", tx.hash()));
        let gas_limit = u256_to_big_decimal(tx.common_data.gas_limit);
        let max_fee_per_gas = u256_to_big_decimal(tx.common_data.max_fee_per_gas);
        let full_fee = u256_to_big_decimal(tx.common_data.full_fee);
        let layer_2_tip_fee = u256_to_big_decimal(tx.common_data.layer_2_tip_fee);
        let sender = tx.common_data.sender.as_bytes();
        let serial_id = tx.serial_id().0 as i64;
        let gas_per_pubdata_limit = u256_to_big_decimal(tx.common_data.gas_per_pubdata_limit);
        let value = u256_to_big_decimal(tx.execute.value);
        let tx_format = tx.common_data.tx_format() as i32;
        let empty_address = Address::default();

        let to_mint = u256_to_big_decimal(tx.common_data.to_mint);
        let refund_recipient = tx.common_data.refund_recipient.as_bytes();

        let secs = (tx.received_timestamp_ms / 1000) as i64;
        let nanosecs = ((tx.received_timestamp_ms % 1000) * 1_000_000) as u32;
        #[allow(deprecated)]
        let received_at = NaiveDateTime::from_timestamp_opt(secs, nanosecs).unwrap();

        let signature = tx_id.as_bytes();

        sqlx::query!(
            r#"
            INSERT INTO
            transactions (
                hash,
                is_priority,
                initiator_address,
                gas_limit,
                max_fee_per_gas,
                gas_per_pubdata_limit,
                data,
                priority_op_id,
                full_fee,
                layer_2_tip_fee,
                contract_address,
                l1_block_number,
                value,
                paymaster,
                paymaster_input,
                tx_format,
                l1_tx_mint,
                l1_tx_refund_recipient,
                received_at,
                signature,
                created_at,
                updated_at
            )
            VALUES
            (
                $1,
                TRUE,
                $2,
                $3,
                $4,
                $5,
                $6,
                $7,
                $8,
                $9,
                $10,
                $11,
                $12,
                $13,
                $14,
                $15,
                $16,
                $17,
                $18,
                $19,
                NOW(),
                NOW()
            )
            ON CONFLICT (hash) DO NOTHING
            "#,
            tx_hash_bytes,
            sender,
            gas_limit,
            max_fee_per_gas,
            gas_per_pubdata_limit,
            json_data,
            serial_id,
            full_fee,
            layer_2_tip_fee,
            contract_address,
            l1_block_number.0 as i32,
            value,
            empty_address.as_bytes(),
            &[] as &[u8],
            tx_format,
            to_mint,
            refund_recipient,
            received_at,
            signature,
        )
        .instrument("insert_transaction_l1")
        .report_latency()
        .with_arg("tx_hash", &tx_hash)
        .fetch_optional(self.storage)
        .await?;
        Ok(())
    }

    pub async fn recorded_deposits(&mut self, tx_ids: &[H256]) -> DalResult<HashSet<H256>> {
        let ids: Vec<_> = tx_ids.iter().map(H256::as_bytes).collect();
        // The length predicate lets PostgreSQL use the partial index without excluding any H256.
        let recorded = sqlx::query!(
            r#"
            SELECT DISTINCT signature AS "txid!" FROM transactions
            WHERE octet_length(signature) = 32 AND signature = ANY($1)
            "#,
            &ids as &[&[u8]],
        )
        .instrument("recorded_deposits")
        .report_latency()
        .fetch_all(self.storage)
        .await?;
        Ok(recorded
            .into_iter()
            .map(|row| H256::from_slice(&row.txid))
            .collect())
    }
}
