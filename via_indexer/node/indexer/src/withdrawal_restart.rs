use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use bitcoin::{
    consensus::encode::serialize_hex, hashes::Hash, Address, Amount, OutPoint, ScriptBuf,
    Transaction, TxOut, Witness,
};
use serde_json::{json, Value};
use via_btc_client::types::{BitcoinError, IndexerError};
use via_indexer_dal::{Connection, ConnectionPool, Indexer, IndexerDal};
use via_test_utils::{
    bitcoin_chain::{fixture_wallets, push, transaction, Chain},
    bitcoin_rpc::BitcoinRpcServer,
    utils::test_wallets,
};
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails};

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

async fn restart(pool: &ConnectionPool<Indexer>, url: &str) -> anyhow::Result<()> {
    let mut reader = crate::tests::reader(pool, url);
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await
}

type OutputRow = (i64, Vec<u8>, i64, String, i64, String, i64, i64);

async fn assert_history(
    storage: &mut Connection<'_, Indexer>,
    height: u32,
    expected: &[OutputRow],
) -> anyhow::Result<()> {
    let saved =
        storage.via_indexer_dal().get_last_processed_l1_block(L1Indexer::module_name()).await?;
    assert_eq!(saved, Some(height));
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
    let (proposal, approval) = chain.bridge_update(&old.governance, &new_bridge, &old.verifiers);
    let id = json!(proposal.compute_txid());
    let old_payment = payment(&mut chain, &old.bridge, &[1]);
    let new_payment = payment(&mut chain, &new_bridge, &[2]);
    let stats = crate::tests::block_stats().await?;
    let expected = [(
        44,
        old_payment.compute_txid().to_byte_array().to_vec(),
        0,
        format!("{:020x}", 1),
        1,
        old.sequencer.to_string(),
        9_000,
        stats["time"].as_i64().unwrap(),
    )];
    // Only the competing branch includes the proposal before the approval.
    let fork = chain.block(41, 1, vec![proposal.clone()]);
    chain.block(41, 0, vec![]);
    chain.block(42, 0, vec![]);
    chain.block(43, 0, vec![approval]);
    chain.block(44, 0, vec![proposal, old_payment, new_payment]);
    let rpc = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |path, req| {
        let at_approval = path == "/at-approval";
        let switched = path == "/switched-back";
        match req["method"].as_str().unwrap() {
            "getblockcount" if at_approval => json!(43),
            "getrawtransaction" if (at_approval || switched) && req["params"][0] == id => {
                let mut reply = chain.answer(&req);
                if req["params"][1] == true {
                    reply["blockhash"] = if switched { json!(fork) } else { Value::Null };
                    reply["confirmations"] = Value::Null;
                }
                reply
            }
            "getblockheader" if switched && req["params"][0] == json!(fork) => {
                let mut reply = chain.answer(&req);
                reply["confirmations"] = json!(3);
                reply
            }
            "getblockhash" if switched && req["params"][0] == 41 => json!(fork),
            "getblockstats" => stats.clone(),
            _ => chain.answer(&req),
        }
    })?;
    for catch_up in [true, false] {
        let pool = ConnectionPool::<Indexer>::test_pool().await;
        let mut observer = pool.connection().await?;
        let details = SystemWalletsDetails::try_from(old.clone())?;
        observer.via_wallet_dal().insert_wallets(&details, 42).await?;
        observer.via_indexer_dal().init_indexer_metadata(L1Indexer::module_name(), 42).await?;
        if !catch_up {
            restart(&pool, &rpc.url("at-approval")).await.unwrap_err();
            assert_history(&mut observer, 42, &[]).await?;
            let error = restart(&pool, &rpc.url("switched-back")).await.unwrap_err();
            assert!(format!("{error:#}").contains("different branches"), "{error:#}");
            assert_history(&mut observer, 42, &[]).await?;
            let saved = observer.via_wallet_dal().get_system_wallets_raw(43).await?.unwrap();
            assert_eq!(SystemWallets::try_from(saved)?, old);
        }
        restart(&pool, &rpc.url("after")).await?;
        assert_history(&mut observer, 44, &expected).await?;
        let saved = observer.via_wallet_dal().get_system_wallets_raw(44).await?.unwrap();
        assert_eq!(SystemWallets::try_from(saved)?, old);
    }
    Ok(())
}

#[tokio::test]
async fn restart_recovers_payments_across_a_bridge_rotation() -> anyhow::Result<()> {
    let mut chain = Chain::default();
    let old = fixture_wallets();
    let new_bridge = test_wallets().bridge;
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
    let stats = crate::tests::block_stats().await?;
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
            "getblockheader" if path == "/reorg" => {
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
            "getblockstats" if path == "/missing-stats" && arg == 43 => Value::Null,
            "getblockstats" => {
                let height = arg.as_u64().unwrap() as u32;
                let hash = chain.canonical[&height];
                let mut reply = stats.clone();
                reply["height"] = json!(height);
                reply["blockhash"] = json!(hash);
                reply["txs"] = json!(chain.block_by_hash(hash).txdata.len());
                reply["time"] = json!(1_600_000_000 + 600 * (height - 42));
                reply
            }
            _ => chain.answer(&req),
        }
    })?;

    let pool = ConnectionPool::<Indexer>::test_pool().await;
    let mut observer = pool.connection().await?;
    let details = SystemWalletsDetails::try_from(old.clone())?;
    observer.via_wallet_dal().insert_wallets(&details, 41).await?;
    observer.via_indexer_dal().init_indexer_metadata(L1Indexer::module_name(), 41).await?;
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

    let result = restart(&pool, &rpc.url("missing-parent")).await;
    assert_history(&mut observer, 41, &[]).await?;
    assert!(matches!(
        result.unwrap_err().downcast_ref(),
        Some(IndexerError::BitcoinClientError(BitcoinError::Rpc(_)))
    ));

    for fault in ["missing-proposal", "missing-stats"] {
        let error = restart(&pool, &rpc.url(fault)).await.unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(BitcoinError::Rpc(_))), "{error:#}");
        assert_history(&mut observer, 41, &[]).await?;
    }
    for (fault, reason) in [
        ("changed-witness", "Invalid proposal block body"),
        ("changed-approval", "Invalid bridge approval block body"),
        ("stale-proposal", "not on the active chain"),
        ("reorg", "replaced by"),
    ] {
        let error = restart(&pool, &rpc.url(fault)).await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{fault} failed with {error:#}");
        assert_history(&mut observer, 41, &[]).await?;
    }

    let saved = observer.via_wallet_dal().get_system_wallets_raw(43).await?.unwrap();
    assert_eq!(SystemWallets::try_from(saved)?, old);

    // Block 44 is visible, but the first successful scan must stop at the approval.
    restart(&pool, &rpc.url("healthy")).await?;
    assert_history(&mut observer, 43, &expected[..9]).await?;
    let saved = observer.via_wallet_dal().get_system_wallets_raw(43).await?.unwrap();
    assert_eq!(SystemWallets::try_from(saved)?.bridge, new_bridge);

    // Older readers could commit payments before saving the checkpoint.
    observer.via_indexer_dal().update_last_processed_l1_block(L1Indexer::module_name(), 41).await?;
    assert_history(&mut observer, 41, &expected[..9]).await?;
    restart(&pool, &rpc.url("healthy")).await?;
    assert_history(&mut observer, 43, &expected[..9]).await?;
    restart(&pool, &rpc.url("healthy")).await?;
    assert_history(&mut observer, 44, &expected).await?;

    // A restart at the saved tip must no longer need the unavailable parent.
    restart(&pool, &rpc.url("missing-parent")).await?;
    assert_history(&mut observer, 44, &expected).await
}
