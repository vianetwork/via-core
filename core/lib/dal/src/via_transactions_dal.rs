use std::collections::HashSet;

use sqlx::types::chrono::NaiveDateTime;
use zksync_db_connection::{
    connection::Connection,
    error::DalResult,
    instrument::{InstrumentExt, Instrumented},
};
use zksync_types::{
    abi,
    l1::{priority_id::ViaPriorityOpId, L1Tx},
    u256_to_big_decimal, Address, ExecuteTransactionCommon, L1BlockNumber, L2BlockNumber,
    Transaction, H256,
};
use zksync_vm_interface::TransactionExecutionResult;

use crate::{via_indexer_dal::BTC_WATCH_OWNER, Core, CoreDal};

#[derive(Debug)]
pub struct ViaTransactionsDal<'c, 'a> {
    pub(crate) storage: &'c mut Connection<'a, Core>,
}

impl ViaTransactionsDal<'_, '_> {
    /// Order execution with scans and recovery, including commits that arrive after cleanup.
    pub(crate) async fn lock_deposits_for_execution(
        &mut self,
        block: L2BlockNumber,
        executions: &[TransactionExecutionResult],
    ) -> DalResult<()> {
        let check = Instrumented::new("lock_deposits_for_execution");
        let mut deposits = Vec::new();
        for result in executions {
            if result.hash != result.transaction.hash() {
                return Err(check.constraint_error(anyhow::anyhow!(
                    "Mismatched execution hash in L2 block {block}"
                )));
            }
            if result.transaction.is_l1() {
                deposits.push(&result.transaction);
            }
        }
        if deposits.is_empty() {
            return Ok(());
        }
        BTC_WATCH_OWNER.acquire(self.storage).await?;
        if !self.deposits_ready(&deposits).await? {
            return Err(check.constraint_error(anyhow::anyhow!(
                "Bitcoin reader has not confirmed all deposits for L2 block {block}"
            )));
        }
        Ok(())
    }

    /// Queue admission is provisional until the block writer repeats this check under the watch lock.
    /// A remote node may omit the Bitcoin height, but the canonical priority ID still commits to it.
    pub async fn deposits_ready(&mut self, deposits: &[&Transaction]) -> DalResult<bool> {
        let Some(saved) = self
            .storage
            .via_indexer_dal()
            .ready_watch_checkpoint()
            .await?
        else {
            return Ok(false);
        };
        let check = Instrumented::new("deposits_ready");
        let mut hashes = Vec::with_capacity(deposits.len());
        let mut priorities = Vec::with_capacity(deposits.len());
        let mut heights = Vec::with_capacity(deposits.len());
        for &tx in deposits {
            let ExecuteTransactionCommon::L1(data) = &tx.common_data else {
                return Err(check.constraint_error(anyhow::anyhow!("Expected a Bitcoin deposit")));
            };
            let priority = data.serial_id.0;
            let height = ViaPriorityOpId(priority).block_number();
            if height == 0
                || height > u64::from(saved.block.height)
                || (data.eth_block != 0 && data.eth_block != height)
                || !tx.execute.factory_deps.is_empty()
            {
                return Ok(false);
            }
            let hash = abi::Transaction::try_from(tx.clone())
                .and_then(|tx| tx.hash())
                .map_err(|err| check.constraint_error(err))?;
            if hash != data.canonical_tx_hash {
                return Ok(false);
            }
            hashes.push(data.canonical_tx_hash.as_bytes());
            priorities.push(priority as i64);
            heights.push(height as i32);
        }

        // Count distinct stored rows so repeating one deposit cannot stand in for another.
        let matched: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*) FROM (
                SELECT hash FROM transactions
                WHERE is_priority AND octet_length(signature) = 32
                  AND miniblock_number IS NULL AND l1_batch_number IS NULL
                  AND (hash, priority_op_id, l1_block_number) IN (
                      SELECT * FROM UNNEST($1::bytea[], $2::bigint[], $3::integer[])
                  )
                FOR UPDATE
            ) AS watched
            "#,
        )
        .bind(hashes)
        .bind(priorities)
        .bind(heights)
        .instrument("deposits_ready")
        .report_latency()
        .fetch_one(self.storage)
        .await?;
        Ok(matched == deposits.len() as i64)
    }

    /// Duplicate L2 hashes skip insertion. Replay checks use the normalized Bitcoin transaction ID.
    /// Adapted from ZKsync Era's L1 insert (store that ID in `signature` so later scans recognize the deposit).
    /// https://github.com/matter-labs/zksync-era/blob/a87358a877e076ab0f8c630456d03fa0227c34b8/core/lib/dal/src/transactions_dal.rs#L56-L161
    pub async fn insert_transaction_l1(
        &mut self,
        tx: &L1Tx,
        l1_block_number: L1BlockNumber,
        tx_id: H256,
    ) -> DalResult<bool> {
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

        let result = sqlx::query!(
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
        .execute(self.storage)
        .await?;
        if result.rows_affected() == 1 {
            return Ok(true);
        }
        // An imported L2 transaction can already occupy this hash.
        // Only a Bitcoin receipt makes the conflict a replay.
        if self.recorded_deposits(&[tx_id]).await?.is_empty() {
            return Err(Instrumented::new("insert_transaction_l1").constraint_error(
                anyhow::anyhow!("Conflicting Bitcoin deposit {tx_id} at transaction {tx_hash}"),
            ));
        }
        Ok(false)
    }

    pub async fn recorded_deposits(&mut self, tx_ids: &[H256]) -> DalResult<HashSet<H256>> {
        let ids: Vec<_> = tx_ids.iter().map(H256::as_bytes).collect();
        // The length predicate lets PostgreSQL use the partial index without excluding any H256.
        let recorded = sqlx::query!(
            r#"
            SELECT DISTINCT signature AS "txid!" FROM transactions
            WHERE is_priority AND priority_op_id IS NOT NULL
              AND octet_length(signature) = 32 AND signature = ANY($1)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;
    use zksync_types::{
        btc_block::ScanCheckpoint, l1::via_l1::ViaL1Deposit, ProtocolVersion, ProtocolVersionId,
    };

    use super::*;
    use crate::{
        tests::{
            create_l2_block_header, mock_execution_result, mock_l2_transaction,
            mock_protocol_upgrade_transaction,
        },
        transactions_dal::TransactionSource,
        ConnectionPool,
    };

    fn deposit(index: usize) -> L1Tx {
        ViaL1Deposit {
            l2_receiver_address: Address::repeat_byte(7),
            amount: 50_000,
            calldata: vec![],
            l1_block_number: 44,
            tx_index: index,
            output_vout: 0,
        }
        .into()
    }

    fn checkpoint(height: u32) -> ScanCheckpoint {
        ScanCheckpoint::at(height, "11".repeat(32).parse().unwrap())
    }

    async fn execute(
        store: &mut Connection<'_, Core>,
        block: &[TransactionExecutionResult],
    ) -> DalResult<()> {
        store
            .transactions_dal()
            .mark_txs_as_executed_in_l2_block(
                L2BlockNumber(8),
                block,
                1.into(),
                ProtocolVersionId::latest(),
                TransactionSource::ViaExternal,
            )
            .await
    }

    async fn execution_store() -> anyhow::Result<Connection<'static, Core>> {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut store = pool.connection().await?;
        store
            .protocol_versions_dal()
            .save_protocol_version_with_tx(&ProtocolVersion::default())
            .await?;
        store
            .blocks_dal()
            .insert_l2_block(&create_l2_block_header(8))
            .await?;
        store
            .via_indexer_dal()
            .init_checkpoint("via_btc_watch", checkpoint(44))
            .await?;
        Ok(store)
    }

    #[tokio::test]
    async fn via_import_cannot_replace_a_watched_deposit_with_an_l2_transaction() -> anyhow::Result<()> {
        let mut store = execution_store().await?;
        let tx = deposit(1);
        store.via_transactions_dal()
            .insert_transaction_l1(&tx, tx.eth_block(), H256::repeat_byte(8)).await?;
        let mut other = mock_l2_transaction();
        other.set_input(vec![1], tx.hash());
        assert!(execute(&mut store, &[mock_execution_result(other)]).await.is_err());
        execute(&mut store, &[mock_execution_result(tx)]).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_prior_l2_import_cannot_silently_discard_a_later_deposit() -> anyhow::Result<()> {
        let mut store = execution_store().await?;
        let tx = deposit(1);
        let mut other = mock_l2_transaction();
        other.set_input(vec![1], tx.hash());
        execute(&mut store, &[mock_execution_result(other)]).await?;
        let id = H256::repeat_byte(8);
        let mut deposits = store.via_transactions_dal();
        let error = deposits.insert_transaction_l1(&tx, tx.eth_block(), id).await.unwrap_err().generalize();
        assert!(error.root_cause().to_string().contains("Conflicting Bitcoin deposit"), "{error:#}");
        assert!(deposits.recorded_deposits(&[id]).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn via_import_l2_signature_is_not_a_deposit_receipt() -> anyhow::Result<()> {
        let mut store = execution_store().await?;
        let txid = H256::repeat_byte(8);
        let mut other = mock_l2_transaction();
        other.common_data.signature = txid.as_bytes().to_vec();
        execute(&mut store, &[mock_execution_result(other)]).await?;
        let mut deposits = store.via_transactions_dal();
        assert!(deposits.recorded_deposits(&[txid]).await?.is_empty());
        let tx = deposit(1);
        deposits.insert_transaction_l1(&tx, tx.eth_block(), txid).await?;
        assert!(deposits.recorded_deposits(&[txid]).await?.contains(&txid));
        Ok(())
    }

    #[tokio::test]
    async fn via_import_preserves_deposits_and_mixed_block_order_on_replay() -> anyhow::Result<()> {
        let mut store = execution_store().await?;
        let mut first = deposit(1);
        let last = deposit(2);
        let ids = [H256::from_low_u64_be(9), H256::from_low_u64_be(10)];
        for (tx, id) in [&first, &last].into_iter().zip(ids) {
            store
                .via_transactions_dal()
                .insert_transaction_l1(tx, tx.eth_block(), id)
                .await?;
        }
        first.common_data.eth_block = 0;
        let mut block = [
            mock_execution_result(mock_protocol_upgrade_transaction()),
            mock_execution_result(first),
            mock_execution_result(mock_l2_transaction()),
            mock_execution_result(last),
        ];
        block[1].call_traces.push(Default::default());
        let expected_trace = block[1].call_trace().unwrap();
        for replay in [false, true] {
            if replay {
                store
                    .transactions_dal()
                    .reset_transactions_state(L2BlockNumber(7))
                    .await?;
            }
            execute(&mut store, &block).await?;
            for (index, tx) in block.iter().enumerate() {
                let row = store
                    .transactions_dal()
                    .get_storage_tx_by_hash(tx.hash)
                    .await?
                    .unwrap();
                assert_eq!(row.miniblock_number, Some(8));
                assert_eq!(row.index_in_block, Some(index as i32));
                if tx.transaction.is_l1() {
                    assert_eq!(row.l1_block_number, Some(44));
                    assert_eq!(row.signature.as_deref(), Some(ids[index / 2].as_bytes()));
                }
            }
            let trace = store
                .transactions_dal()
                .get_call_trace(block[1].hash)
                .await?
                .unwrap()
                .0;
            assert_eq!(trace, expected_trace);
            assert!(execute(&mut store, &block).await.is_err());
        }
        Ok(())
    }

    async fn watched_deposit(
        height: u32,
    ) -> anyhow::Result<(ConnectionPool<Core>, Connection<'static, Core>, L1Tx)> {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut store = pool.connection().await?;
        let tx = deposit(1);
        store
            .via_indexer_dal()
            .init_checkpoint("via_btc_watch", checkpoint(height))
            .await?;
        store
            .via_transactions_dal()
            .insert_transaction_l1(&tx, tx.eth_block(), H256::repeat_byte(8))
            .await?;
        Ok((pool, store, tx))
    }

    #[tokio::test]
    async fn via_import_requires_a_distinct_matching_observation_for_each_deposit(
    ) -> anyhow::Result<()> {
        let (_, mut store, tx) = watched_deposit(43).await?;
        let observed = Transaction::from(tx.clone());
        assert!(
            !store
                .via_transactions_dal()
                .deposits_ready(&[&observed])
                .await?
        );
        store
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", checkpoint(44), &Default::default())
            .await?;
        assert!(
            store
                .via_transactions_dal()
                .deposits_ready(&[&observed])
                .await?
        );
        let mut different = tx.clone();
        different.execute.calldata.push(1);
        let mut wrong_height = tx.clone();
        wrong_height.common_data.eth_block = 43;
        assert!(
            !store
                .via_transactions_dal()
                .deposits_ready(&[&observed, &observed])
                .await?
        );
        for other in [deposit(2), different, wrong_height] {
            assert!(
                !store
                    .via_transactions_dal()
                    .deposits_ready(&[&other.into()])
                    .await?
            );
        }
        store
            .via_l1_block_dal()
            .insert_reorg_metadata(44, 0)
            .await?;
        assert!(
            !store
                .via_transactions_dal()
                .deposits_ready(&[&observed])
                .await?
        );
        Ok(())
    }

    async fn wait_until_blocked<T>(
        blocker: &mut Connection<'_, Core>,
        pid: i32,
        task: &tokio::task::JoinHandle<T>,
    ) -> anyhow::Result<()> {
        timeout(Duration::from_secs(8), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
            )
            .bind(pid)
            .fetch_one(blocker.conn())
            .await?
            {
                assert!(!task.is_finished());
                tokio::task::yield_now().await;
            }
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn cleanup_waits_for_the_external_block_to_commit_or_roll_back() -> anyhow::Result<()> {
        for commit in [false, true] {
            let (pool, mut writer, tx) = watched_deposit(44).await?;
            let mut reader = pool.connection().await?;
            let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(reader.conn())
                .await?;
            let mut block = writer.start_transaction().await?;
            execute(&mut block, &[mock_execution_result(tx)]).await?;
            let cleanup = tokio::spawn(async move {
                let mut owner = BTC_WATCH_OWNER.begin(&mut reader).await?;
                owner
                    .via_l1_block_dal()
                    .list_l1_batches_with_priority_txs(44)
                    .await
            });
            wait_until_blocked(&mut block, pid, &cleanup).await?;
            if commit {
                block.commit().await?;
            } else {
                block.rollback().await?;
            }
            assert_eq!(
                timeout(Duration::from_secs(8), cleanup).await???,
                commit.then_some(0)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn via_import_rechecks_after_a_queued_scan_or_cleanup_commits() -> anyhow::Result<()> {
        for scan in [false, true] {
            let pool = ConnectionPool::<Core>::test_pool().await;
            let mut watch = pool.connection().await?;
            let mut writer = pool.connection().await?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(writer.conn())
                .await?;
            let tx = deposit(1);
            let hash = tx.hash();
            watch
                .via_indexer_dal()
                .init_checkpoint("via_btc_watch", checkpoint(43))
                .await?;
            let mut owner = BTC_WATCH_OWNER.begin(&mut watch).await?;
            if scan {
                owner
                    .via_transactions_dal()
                    .insert_transaction_l1(&tx, tx.eth_block(), H256::repeat_byte(8))
                    .await?;
                owner
                    .via_indexer_dal()
                    .advance_checkpoint("via_btc_watch", checkpoint(44), &Default::default())
                    .await?;
            } else {
                owner
                    .via_l1_block_dal()
                    .insert_reorg_metadata(44, 0)
                    .await?;
                owner.via_l1_block_dal().delete_l1_reorg(43).await?;
                assert_eq!(
                    owner
                        .via_l1_block_dal()
                        .list_l1_batches_with_priority_txs(44)
                        .await?,
                    None
                );
            }

            let write =
                tokio::spawn(
                    async move { execute(&mut writer, &[mock_execution_result(tx)]).await },
                );
            wait_until_blocked(&mut owner, pid, &write).await?;
            owner.commit().await?;
            let result = timeout(Duration::from_secs(8), write).await??;
            assert_eq!(result.is_ok(), scan, "{result:?}");
            let row = watch
                .transactions_dal()
                .get_storage_tx_by_hash(hash)
                .await?;
            assert_eq!(row.and_then(|tx| tx.miniblock_number), scan.then_some(8));
        }
        Ok(())
    }

    #[tokio::test]
    async fn via_import_rejects_a_snapshot_older_than_the_recovery_marker() -> anyhow::Result<()> {
        let (pool, mut writer, tx) = watched_deposit(44).await?;
        let mut block = writer
            .transaction_builder()?
            .set_isolation(crate::IsolationLevel::RepeatableRead)
            .build()
            .await?;
        assert!(block
            .via_indexer_dal()
            .ready_watch_checkpoint()
            .await?
            .is_some());
        let mut reader = pool.connection().await?;
        let mut owner = BTC_WATCH_OWNER.begin(&mut reader).await?;
        owner
            .via_l1_block_dal()
            .insert_reorg_metadata(44, 0)
            .await?;
        owner.commit().await?;

        let hash = tx.hash();
        let result = execute(&mut block, &[mock_execution_result(tx)]).await;
        block.commit().await?;
        let row = reader
            .transactions_dal()
            .get_storage_tx_by_hash(hash)
            .await?
            .unwrap();
        assert_eq!(row.miniblock_number, None);
        let error = result.unwrap_err().generalize();
        assert!(format!("{error:#}").contains("READ COMMITTED"), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn skipped_deposit_update_rolls_back_the_entire_import() -> anyhow::Result<()> {
        let (_, mut store, tx) = watched_deposit(44).await?;
        sqlx::query("CREATE FUNCTION skip_update() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'")
            .execute(store.conn()).await?;
        sqlx::query("CREATE TRIGGER skip_deposit BEFORE UPDATE ON transactions FOR EACH ROW EXECUTE FUNCTION skip_update()")
            .execute(store.conn()).await?;
        let block = [
            mock_execution_result(mock_l2_transaction()),
            mock_execution_result(tx),
        ];
        let err = execute(&mut store, &block).await.unwrap_err().generalize();
        assert!(format!("{err:#}").contains("updated 0"), "{err:#}");
        assert!(store
            .transactions_dal()
            .get_storage_tx_by_hash(block[0].hash)
            .await?
            .is_none());
        Ok(())
    }
}
