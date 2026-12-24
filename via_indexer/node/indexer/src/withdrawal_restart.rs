use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use bitcoin::{
    consensus::encode::serialize_hex, hashes::Hash, Address, Amount, OutPoint, ScriptBuf,
    Transaction, TxOut, Witness,
};
use serde_json::{json, Value};
use via_btc_client::{
    indexer::BitcoinInscriptionIndexer,
    types::{BitcoinError, IndexerError},
};
use via_indexer_dal::{Connection, ConnectionPool, Indexer, IndexerDal};
use via_indexer_storage_init::ViaIndexerStorageInitializer;
use via_test_utils::{
    bitcoin_chain::{fixture_wallets, push, regtest_client, transaction, Chain},
    bitcoin_rpc::BitcoinRpcServer,
    utils::test_wallets,
};
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};
use zksync_types::via_wallet::SystemWallets;

use crate::L1Indexer;

pub(super) fn payment(chain: &mut Chain, bridge: &Address, events: &[u16]) -> Transaction {
    let parent = transaction(vec![TxOut {
        value: Amount::from_sat(10_000 * events.len() as u64),
        script_pubkey: bridge.script_pubkey(),
    }]);
    let outpoint = OutPoint::new(parent.compute_txid(), 0);
    chain.transactions.insert(outpoint.txid.to_string(), parent);

    let recipient = TxOut {
        value: Amount::from_sat(9_000),
        script_pubkey: fixture_wallets().sequencer.script_pubkey(),
    };
    let mut output = vec![recipient; events.len()];
    let mut data = b"VIA_WI\0".to_vec();
    for event in events {
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&event.to_be_bytes());
    }
    output
        .push(TxOut { value: Amount::ZERO, script_pubkey: ScriptBuf::new_op_return(push(&data)) });
    let mut tx = transaction(output);
    tx.input[0].previous_output = outpoint;
    // Storing the witness ID instead of the transaction ID must fail the test.
    tx.input[0].witness = Witness::from_slice(&[[0; 64]]);
    tx
}

async fn restart(
    pool: &ConnectionPool<Indexer>,
    genesis: &ViaGenesisConfig,
    url: &str,
) -> anyhow::Result<()> {
    let client = regtest_client(url);
    let wallets = ViaIndexerStorageInitializer::new(
        pool.clone(),
        client.clone(),
        genesis.clone(),
        L1Indexer::module_name(),
        false,
    )
    .indexer_wallets()
    .await?;
    let scanner = BitcoinInscriptionIndexer::new(client, wallets.into());
    L1Indexer::new(ViaBtcWatchConfig::for_tests(), scanner, pool.clone())
        .loop_iteration(pool.connection().await?)
        .await
}

type OutputRow = (i64, Vec<u8>, i64, String, i64, String, i64, i64);

async fn assert_history(
    storage: &mut Connection<'_, Indexer>,
    height: u32,
    expected: &[OutputRow],
) -> anyhow::Result<()> {
    let saved = storage.via_indexer_dal().read_checkpoint(L1Indexer::module_name()).await?;
    assert_eq!(saved.map(|position| position.block.height), Some(height));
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
async fn proposal_mined_after_approval_keeps_the_old_bridge_on_restart_and_catch_up(
) -> anyhow::Result<()> {
    let mut chain = Chain::default();
    let old = fixture_wallets();
    let new_bridge = test_wallets().bridge;
    let active = chain.block(41, 0, vec![]);
    let genesis = chain.bootstrap_at(42, &old);
    let start = chain.checkpoint(42);
    let (proposal, approval) = chain.bridge_update(&old.governance, &new_bridge, &old.verifiers);
    let id = json!(proposal.compute_txid());
    assert_ne!(id, genesis.bootstrap_txids[0]);
    let old_payment = payment(&mut chain, &old.bridge, &[1]);
    let new_payment = payment(&mut chain, &new_bridge, &[2]);
    let expected = [(
        44,
        old_payment.compute_txid().to_byte_array().to_vec(),
        0,
        format!("{:020x}", 1),
        1,
        old.sequencer.to_string(),
        9_000,
        1_600_001_200,
    )];
    // Only the competing branch includes the proposal before the approval.
    let fork = chain.block(41, 1, vec![proposal.clone()]);
    chain.canonical.insert(41, active);
    chain.block(43, 0, vec![approval]);
    chain.block(44, 0, vec![proposal, old_payment, new_payment]);
    let rpc = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |path, req| {
        let at_approval = path == "/at-approval";
        let stale = path == "/stale-proposal";
        match req["method"].as_str().unwrap() {
            "getblockheader" if at_approval && req["params"][0] == json!(start.block.hash) => {
                let mut header = chain.answer(&req);
                header["confirmations"] = json!(2);
                header
            }
            "getrawtransaction" if (at_approval || stale) && req["params"][0] == id => {
                let mut reply = chain.answer(&req);
                if req["params"][1] == true {
                    reply["blockhash"] = if stale { json!(fork) } else { Value::Null };
                }
                reply
            }
            _ => chain.answer(&req),
        }
    })?;
    let pool = ConnectionPool::<Indexer>::test_pool().await;
    let mut observer = pool.connection().await?;
    for (path, reason) in
        [("at-approval", "no block inclusion"), ("stale-proposal", "not on the active chain")]
    {
        let error = restart(&pool, &genesis, &rpc.url(path)).await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert_history(&mut observer, 42, &[]).await?;
        assert_eq!(observer.via_indexer_dal().wallets_at(43).await?, old);
    }
    restart(&pool, &genesis, &rpc.url("after")).await?;
    assert_history(&mut observer, 43, &[]).await?;
    restart(&pool, &genesis, &rpc.url("after")).await?;
    assert_history(&mut observer, 44, &expected).await?;
    assert_eq!(observer.via_indexer_dal().wallets_at(44).await?, old);
    Ok(())
}

#[tokio::test]
async fn restart_recovers_payments_across_a_bridge_rotation() -> anyhow::Result<()> {
    let mut chain = Chain::default();
    let old = fixture_wallets();
    let new_bridge = test_wallets().bridge;
    let rotated = SystemWallets { bridge: new_bridge.clone(), ..old.clone() };
    // Event 1 appears twice. All outputs have the same script and amount.
    let first = payment(&mut chain, &old.bridge, &[2, 1]);
    let second = payment(&mut chain, &old.bridge, &[4, 3, 6, 5, 1, 7, 8]);
    let third = payment(&mut chain, &new_bridge, &[9]);
    let missing_parent = json!(second.input[0].previous_output.txid);
    let first_payment = (42, first.compute_txid(), 1_600_000_000);
    let second_payment = (43, second.compute_txid(), 1_600_000_600);
    let third_payment = (44, third.compute_txid(), 1_600_001_200);
    let (proposal, approval) = chain.bridge_update(&old.governance, &new_bridge, &old.verifiers);
    let proposal_id = json!(proposal.compute_txid());
    let genesis = chain.bootstrap_at(41, &old);
    let start = chain.checkpoint(41);
    let stale = chain.block(42, 1, vec![proposal.clone()]);
    let mined = chain.block(42, 0, vec![first, proposal]);
    let replacement = chain.block(43, 1, vec![]);
    let approved = chain.block(43, 0, vec![approval, second]);
    chain.block(44, 0, vec![third]);

    let mut changed_witness = chain.block_by_hash(mined).clone();
    changed_witness.txdata.last_mut().unwrap().input[0].witness.push([7]);
    assert!(changed_witness.check_merkle_root());
    let mut changed_approval = chain.block_by_hash(approved).clone();
    changed_approval.txdata[1].output[0].value = Amount::from_sat(50_000);
    let replaced = AtomicBool::new(false);
    let rpc = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |path, req| {
        let arg = &req["params"][0];
        match req["method"].as_str().unwrap() {
            "getblock" if path == "/changed-witness" && arg == &json!(mined) => {
                json!(serialize_hex(&changed_witness))
            }
            "getblock" if path == "/changed-approval" && arg == &json!(approved) => {
                json!(serialize_hex(&changed_approval))
            }
            "getrawtransaction" if path == "/stale-proposal" && arg == &proposal_id => {
                let mut reply = chain.answer(&req);
                reply["blockhash"] = json!(stale);
                reply
            }
            "getblockheader" if path == "/reorg" && arg == &json!(mined) => {
                replaced.store(true, Ordering::SeqCst);
                chain.answer(&req)
            }
            "getblockhash" if path == "/reorg" && arg == 43 && replaced.load(Ordering::SeqCst) => {
                json!(replacement)
            }
            "getrawtransaction" if path == "/missing-proposal" && arg == &proposal_id => {
                Value::Null
            }
            "getrawtransaction" if path == "/missing-parent" && arg == &missing_parent => {
                Value::Null
            }
            _ => chain.answer(&req),
        }
    })?;

    let pool = ConnectionPool::<Indexer>::test_pool().await;
    let mut observer = pool.connection().await?;
    let receiver = old.sequencer.to_string();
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
        (third_payment, 0, 9),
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
    // Nine outputs spend the old bridge through block 43 and the tenth spends the new one in 44.
    let old_outputs = &expected[..9];

    let result = restart(&pool, &genesis, &rpc.url("missing-parent")).await;
    assert_history(&mut observer, 41, &[]).await?;
    assert!(matches!(
        result.unwrap_err().downcast_ref(),
        Some(IndexerError::BitcoinClientError(BitcoinError::Rpc(_)))
    ));

    let error = restart(&pool, &genesis, &rpc.url("missing-proposal")).await.unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(BitcoinError::Rpc(_))), "{error:#}");
    assert_history(&mut observer, 41, &[]).await?;
    for (fault, reason) in [
        ("changed-witness", "Invalid Bitcoin block body"),
        ("changed-approval", "Invalid Bitcoin block body"),
        ("stale-proposal", "not on the active chain"),
        ("reorg", "replaced by"),
    ] {
        let error = restart(&pool, &genesis, &rpc.url(fault)).await.unwrap_err();
        assert!(!error.is::<zksync_types::btc_block::ReplacedBlock>(), "{error:#}");
        assert!(format!("{error:#}").contains(reason), "{fault} failed with {error:#}");
        assert_history(&mut observer, 41, &[]).await?;
    }

    assert_eq!(observer.via_indexer_dal().wallets_at(43).await?, old);

    for (node, height, outputs) in [
        // Block 44 is visible, but the first successful scan must stop at the approval.
        ("healthy", 43, old_outputs),
        ("healthy", 44, &expected[..]),
        // A restart at the saved tip must no longer need the unavailable parent.
        ("missing-parent", 44, &expected[..]),
    ] {
        restart(&pool, &genesis, &rpc.url(node)).await?;
        assert_history(&mut observer, height, outputs).await?;
        assert_eq!(observer.via_indexer_dal().wallets_at(42).await?, old);
        assert_eq!(observer.via_indexer_dal().wallets_at(43).await?, rotated);
    }

    // Restoring only the scan position cannot prove which branch supplied the ten outputs.
    observer
        .via_indexer_dal()
        .advance_checkpoint(L1Indexer::module_name(), start, &Default::default())
        .await?;
    restart(&pool, &genesis, &rpc.url("healthy")).await?;
    let stopped: bool = sqlx::query_scalar("SELECT stopped FROM indexer_metadata")
        .fetch_one(observer.conn())
        .await?;
    assert!(stopped);
    assert_eq!(observer.via_indexer_dal().wallets_at(43).await?, rotated);
    for _ in 0..2 {
        restart(&pool, &genesis, &rpc.url("healthy")).await?;
    }
    assert_eq!(observer.via_indexer_dal().wallets_at(43).await?, rotated);
    assert_history(&mut observer, 44, &expected).await
}
