use std::{sync::Arc, time::Duration};

use bitcoin::{
    absolute, blockdata::constants::genesis_block, consensus::encode::serialize_hex, hashes::Hash,
    script::PushBytesBuf, transaction, Amount, Block, Network, OutPoint, ScriptBuf, Transaction,
    TxIn, TxOut, Witness,
};
use serde_json::{json, Value};
use via_btc_client::{
    client::BitcoinClient,
    indexer::BitcoinInscriptionIndexer,
    inscriber::test_utils::MockBitcoinOps,
    traits::BitcoinOps,
    types::{BitcoinError, IndexerError, NodeAuth},
};
use via_indexer_dal::{Connection, ConnectionPool, Indexer, IndexerDal};
use via_test_utils::{bitcoin_rpc::BitcoinRpcServer, utils::test_wallets};
use zksync_config::{configs::via_btc_client::ViaBtcClientConfig, ViaBtcWatchConfig};
use zksync_types::via_wallet::SystemWalletsDetails;

use crate::L1Indexer;

fn payment_block(events: &[u16]) -> (Transaction, Block) {
    let wallets = test_wallets();
    let parent = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn::default()],
        output: vec![TxOut {
            value: Amount::from_sat(10_000 * events.len() as u64),
            script_pubkey: wallets.bridge.script_pubkey(),
        }],
    };
    let recipient =
        TxOut { value: Amount::from_sat(9_000), script_pubkey: wallets.sequencer.script_pubkey() };
    let mut output = vec![recipient; events.len()];
    let mut data = b"VIA_WI\0".to_vec();
    for event in events {
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&event.to_be_bytes());
    }
    output.push(TxOut {
        value: Amount::ZERO,
        script_pubkey: ScriptBuf::new_op_return(PushBytesBuf::try_from(data).unwrap()),
    });
    let mut block = genesis_block(Network::Regtest);
    block.txdata = vec![Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(parent.compute_txid(), 0),
            // Give the payment a distinct witness ID so storing it in place of the txid fails the test.
            witness: Witness::from_slice(&[[0; 64]]),
            ..TxIn::default()
        }],
        output,
    }];
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    (parent, block)
}

async fn restart(pool: &ConnectionPool<Indexer>, url: &str) -> anyhow::Result<()> {
    let client =
        Arc::new(BitcoinClient::new(url, NodeAuth::None, ViaBtcClientConfig::for_tests())?);
    let scanner = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(test_wallets()));
    let config = ViaBtcWatchConfig { start_l1_block_number: 42, ..ViaBtcWatchConfig::for_tests() };
    let mut reader = L1Indexer::new(config, scanner, client, pool.clone()).await?;
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await
}

type OutputRow = (i64, Vec<u8>, i64, String, i64, String, i64, i64);

async fn assert_history(
    storage: &mut Connection<'_, Indexer>,
    height: u64,
    expected: &[OutputRow],
) -> anyhow::Result<()> {
    let saved =
        storage.via_indexer_dal().get_last_processed_l1_block(L1Indexer::module_name()).await?;
    assert_eq!(saved, height);
    let rows: Vec<OutputRow> = sqlx::query_as(
        "SELECT block_number, tx_id, vout, id, l2_tx_log_index, receiver, value, timestamp
         FROM withdrawals ORDER BY block_number, vout",
    )
    .fetch_all(storage.conn())
    .await?;
    assert_eq!(rows, expected);
    Ok(())
}

#[tokio::test]
async fn restart_recovers_all_outputs_after_read_and_write_interruptions() -> anyhow::Result<()> {
    // Both payments include event 1.
    // Every output pays the same amount to the same script.
    let (parent_a, first) = payment_block(&[2, 1]);
    let (parent_b, mut second) = payment_block(&[4, 3, 6, 5, 1, 7, 8]);
    second.header.prev_blockhash = first.block_hash();
    second.header.time += 600;
    let first_payment = (42, first.txdata[0].compute_txid(), first.header.time);
    let second_payment = (43, second.txdata[0].compute_txid(), second.header.time);
    let chain = [(42, parent_a, first), (43, parent_b, second)];
    let mut stats = json!(MockBitcoinOps::default().get_block_stats(0).await?);
    // Bitcoin Core sends these five values as an array, while the RPC crate serializes a struct.
    stats["feerate_percentiles"] = json!([0, 0, 0, 0, 0]);
    stats["txs"] = json!(1);
    let rpc = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |path, req| {
        let arg = &req["params"][0];
        for (height, parent, block) in &chain {
            match req["method"].as_str().unwrap() {
                "getblockcount" => return json!(43),
                "getblockhash" if arg == height => return json!(block.block_hash()),
                "getblock" if arg == &json!(block.block_hash()) => {
                    return json!(serialize_hex(block))
                }
                "getrawtransaction" if arg == &json!(parent.compute_txid()) => {
                    if *height == 43 && path == "/missing-parent" {
                        return Value::Null;
                    }
                    return json!(serialize_hex(parent));
                }
                "getblockstats" if arg == height => {
                    if *height == 43 && path == "/missing-stats" {
                        return Value::Null;
                    }
                    let mut reply = stats.clone();
                    reply["height"] = json!(height);
                    reply["blockhash"] = json!(block.block_hash());
                    reply["time"] = json!(block.header.time);
                    return reply;
                }
                _ => {}
            }
        }
        panic!("unexpected Bitcoin RPC: {req}");
    })?;

    let pool = ConnectionPool::<Indexer>::test_pool().await;
    let mut observer = pool.connection().await?;
    let details = SystemWalletsDetails::try_from(test_wallets())?;
    observer.via_wallet_dal().insert_wallets(&details, 41).await?;
    observer.via_indexer_dal().init_indexer_metadata(L1Indexer::module_name(), 41).await?;
    let receiver = test_wallets().sequencer.to_string();
    let expected = [
        (first_payment, 0, 2),
        (first_payment, 1, 1),
        (second_payment, 0, 4),
        (second_payment, 1, 3),
        (second_payment, 2, 6),
        (second_payment, 3, 5),
        (second_payment, 4, 1),
        (second_payment, 5, 7),
        (second_payment, 6, 8),
    ]
    .map(|((height, txid, time), vout, event)| {
        (
            height,
            txid.to_byte_array().to_vec(),
            vout,
            format!("{event:020x}"),
            event,
            receiver.clone(),
            9_000,
            i64::from(time),
        )
    });

    let result = restart(&pool, &rpc.url("missing-parent")).await;
    assert_history(&mut observer, 41, &[]).await?;
    assert!(matches!(
        result.unwrap_err().downcast_ref(),
        Some(IndexerError::BitcoinClientError(BitcoinError::Rpc(_)))
    ));

    let error = restart(&pool, &rpc.url("missing-stats")).await.unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(BitcoinError::Rpc(_))));
    assert_history(&mut observer, 41, &[]).await?;

    restart(&pool, &rpc.url("healthy")).await?;
    assert_history(&mut observer, 43, &expected).await?;

    // Older readers could commit payments before saving the checkpoint.
    observer.via_indexer_dal().update_last_processed_l1_block(L1Indexer::module_name(), 41).await?;
    assert_history(&mut observer, 41, &expected).await?;
    restart(&pool, &rpc.url("healthy")).await?;
    assert_history(&mut observer, 43, &expected).await?;

    // A restart at the saved tip must no longer need the unavailable parent.
    restart(&pool, &rpc.url("missing-parent")).await?;
    assert_history(&mut observer, 43, &expected).await
}
