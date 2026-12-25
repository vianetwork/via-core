use bitcoin::{hashes::Hash, Address, Amount, Network, ScriptBuf, WPubkeyHash};
use via_btc_client::types::NodeAuth;
use via_verifier_dal::via_transactions_dal::L1ToL2Transaction;
use via_verifier_types::withdrawal::{CompleteWithdrawalBatch, WithdrawalRequest};
use zksync_db_connection::instrument::InstrumentExt;
use zksync_config::configs::via_btc_client::ViaBtcClientConfig;
use zksync_types::{
    btc_block::{BitcoinBlock, ScanCheckpoint},
    Address as L2Address, H256,
};

use super::*;

fn wallet() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([7; 20]))
}

fn source_hash(height: i64) -> bitcoin::BlockHash {
    bitcoin::BlockHash::from_byte_array([u8::try_from(height).unwrap(); 32])
}

async fn seed_verifiers(storage: &mut Connection<'_, Verifier>, count: u8) -> Vec<String> {
    use zksync_types::via_wallet::{SystemWalletsDetails, WalletInfo, WalletRole};

    let verifiers: Vec<_> = (0..count)
        .map(|index| {
            Address::from_script(
                &ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([30 + index; 20])),
                Network::Regtest,
            )
            .unwrap()
        })
        .collect();
    let bridge = Address::from_script(&wallet(), Network::Regtest).unwrap();
    let wallets = SystemWalletsDetails(
        WalletRole::all_roles()
            .iter()
            .map(|&role| {
                let addresses = if role == WalletRole::Verifier {
                    verifiers.clone()
                } else {
                    vec![bridge.clone()]
                };
                (
                    role,
                    WalletInfo {
                        addresses,
                        txid: bitcoin::Txid::all_zeros(),
                    },
                )
            })
            .collect(),
    );
    storage
        .via_indexer_dal()
        .insert_wallets(&wallets, 9)
        .await
        .unwrap();
    verifiers.iter().map(ToString::to_string).collect()
}

async fn import_batch(
    storage: &mut Connection<'_, Verifier>,
    number: u32,
    deposit_height: Option<i64>,
    source_height: i64,
) -> (CompleteWithdrawalBatch, Vec<u8>) {
    let hash = H256::from_low_u64_be(u64::from(number));
    let batch = CompleteWithdrawalBatch {
        batch_number: number,
        chain_id: 270,
        network: Network::Regtest,
        protocol_version: 1,
        blob_id: format!("blob-{number}"),
        pubdata_hash: H256::repeat_byte(9),
        start_block: u64::from(number),
        end_block: u64::from(number),
        pubdata: vec![1, 2, 3],
        receipts: vec![],
        withdrawals: vec![WithdrawalRequest {
            id: format!("{number:020x}"),
            receiver: Address::from_script(
                &ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([8; 20])),
                Network::Regtest,
            )
            .unwrap(),
            amount: Amount::from_sat(10_000),
            l2_sender: L2Address::repeat_byte(3),
            l2_tx_hash: hash,
            l2_tx_log_index: 0,
        }],
        nonpayable: vec![],
    };
    let proof = hash.as_bytes().to_vec();
    storage
        .via_l1_block_dal()
        .insert_l1_block(source_height, source_hash(source_height).to_string())
        .await
        .unwrap();
    sqlx::query("INSERT INTO via_votable_transactions(l1_batch_number,l1_batch_hash,prev_l1_batch_hash,proof_blob_id,proof_reveal_tx_id,pubdata_blob_id,pubdata_reveal_tx_id,da_identifier,is_finalized,l1_batch_status,source_l1_block_number,source_l1_block_hash,proof_l1_block_number,proof_l1_block_hash) VALUES($1,$2,$2,$3,$2,$4,$5,'fixture',TRUE,TRUE,$6,$7,$6,$7)")
        .bind(i64::from(number))
        .bind(&proof)
        .bind(format!("proof-{number}"))
        .bind(&batch.blob_id)
        .bind(format!("pubdata-{number}"))
        .bind(source_height)
        .bind(source_hash(source_height).to_string())
        .instrument("reverter_test_source")
        .execute(storage)
        .await
        .unwrap();
    if let Some(deposit_height) = deposit_height {
        storage
            .via_transactions_dal()
            .insert_transaction(L1ToL2Transaction {
                priority_id: i64::from(number),
                tx_id: hash,
                receiver: "fixture".into(),
                value: 10_000,
                calldata: vec![],
                canonical_tx_hash: hash,
                l1_block_number: deposit_height,
            })
            .await
            .unwrap();
        storage
            .via_transactions_dal()
            .update_transaction(&hash, true, i64::from(number))
            .await
            .unwrap();
    }
    storage
        .via_withdrawal_dal()
        .import_complete_batch(wallet().as_bytes(), &proof, &batch)
        .await
        .unwrap();
    (batch, proof)
}

fn reverter(pool: ConnectionPool<Verifier>) -> ViaVerifierBlockReverter {
    let client =
        BitcoinClient::new("http://127.0.0.1:0", NodeAuth::None, ViaBtcClientConfig::for_tests())
            .unwrap();
    ViaVerifierBlockReverter::new(pool, ViaReorgDetectorConfig::for_tests(), Arc::new(client))
}

async fn snapshot(storage: &mut Connection<'_, Verifier>) -> anyhow::Result<Vec<String>> {
    let mut rows = Vec::new();
    for table in [
        "via_l1_blocks",
        "via_l1_reorg",
        "via_indexer_metadata",
        "via_wallets",
        "via_transactions",
        "via_votes",
        "via_votable_transactions",
        "via_withdrawal_active_wallet",
        "via_withdrawal_batches",
        "via_withdrawal_expected",
        "via_withdrawal_origins",
        "via_withdrawal_holds",
    ] {
        let query = format!("SELECT to_jsonb(t)::text FROM {table} AS t ORDER BY 1");
        rows.push(table.to_owned());
        rows.extend(sqlx::query_scalar::<_, String>(&query).fetch_all(storage.conn()).await?);
    }
    Ok(rows)
}

#[tokio::test]
async fn recovery_keeps_every_consumed_source_and_blocks_new_withdrawal_authority(
) -> anyhow::Result<()> {
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    let verifiers = seed_verifiers(&mut storage, 2).await;
    for height in 9..=12 {
        storage
            .via_l1_block_dal()
            .insert_l1_block(height, source_hash(height).to_string())
            .await?;
    }
    let (_, proof_id) = import_batch(&mut storage, 2, Some(10), 9).await;
    import_batch(&mut storage, 4, Some(12), 9).await;
    assert_eq!(
        storage.via_transactions_dal().get_l1_batch_number_affected_by_reorg(9).await?,
        Some(2)
    );
    let id = storage.via_votes_dal().get_votable_transaction_id(&proof_id).await?.unwrap();
    storage
        .via_votes_dal()
        .insert_vote(id, &verifiers[0], true, Some((10, source_hash(10))))
        .await?;
    storage
        .via_indexer_dal()
        .init_checkpoint("via_btc_watch", ScanCheckpoint::at(12, source_hash(12)))
        .await?;
    storage.via_withdrawal_dal().verify_withdrawal_wallet(wallet().as_bytes()).await?;
    // A legacy marker can name the last affected batch instead of the first.
    storage.via_l1_block_dal().insert_reorg_metadata(10, 4).await?;
    let before = snapshot(&mut storage).await?;
    for _ in 0..2 {
        let error = reverter(pool.clone()).loop_iteration(&mut storage).await.unwrap_err();
        assert!(error.to_string().contains("Saved work depends on block 12"), "{error:#}");
        let error = storage
            .via_withdrawal_dal()
            .verify_withdrawal_wallet(wallet().as_bytes())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("recovery in progress"), "{error:#}");
        assert_eq!(snapshot(&mut storage).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn zero_batch_marker_preserves_a_pending_deposit_above_the_checkpoint() -> anyhow::Result<()>
{
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    storage
        .via_indexer_dal()
        .init_checkpoint("via_btc_watch", ScanCheckpoint::at(9, source_hash(9)))
        .await?;
    storage.via_l1_block_dal().insert_l1_block(10, source_hash(10).to_string()).await?;
    storage
        .via_transactions_dal()
        .insert_transaction(L1ToL2Transaction {
            priority_id: 1,
            tx_id: H256::repeat_byte(3),
            receiver: "pending".into(),
            value: 10_000,
            calldata: vec![],
            canonical_tx_hash: H256::repeat_byte(4),
            l1_block_number: 10,
        })
        .await?;
    storage.via_l1_block_dal().insert_reorg_metadata(10, 0).await?;
    let before = snapshot(&mut storage).await?;
    let error = reverter(pool).loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("does not cover"), "{error:#}");
    assert_eq!(snapshot(&mut storage).await?, before);
    Ok(())
}

#[tokio::test]
async fn unproved_or_dependent_checkpoint_cannot_release_the_marker() -> anyhow::Result<()> {
    let saved = ScanCheckpoint::at(9, source_hash(9));
    let dependent = ScanCheckpoint {
        required: Some(BitcoinBlock { height: 11, hash: source_hash(11) }),
        ..saved
    };
    for (position, batch, reason) in [
        (None, 0, "Missing verifier checkpoint"),
        (Some(ScanCheckpoint::at(0, source_hash(0))), 0, "zero history checkpoint"),
        (Some(dependent), 0, "Saved work depends on block 11"),
        (Some(saved), 1, "Batch 1 is affected"),
    ] {
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        if let Some(position) = position {
            storage.via_indexer_dal().init_checkpoint("via_btc_watch", position).await?;
        }
        storage.via_l1_block_dal().insert_l1_block(10, source_hash(10).to_string()).await?;
        storage.via_l1_block_dal().insert_reorg_metadata(10, batch).await?;
        let before = snapshot(&mut storage).await?;
        let error = reverter(pool.clone()).loop_iteration(&mut storage).await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert_eq!(snapshot(&mut storage).await?, before);
    }
    Ok(())
}
