use super::*;

const DIFFERS: &str = "differs from its stored blocks";

/// The ledger written with each block must expose a damaged or mixed restore on either branch.
#[tokio::test]
async fn a_history_that_differs_from_its_ledger_is_never_replaced() -> anyhow::Result<()> {
    for damage in [
        "DELETE FROM deposits WHERE block_number = 2",
        "UPDATE deposits SET value = value + 1",
        "UPDATE deposits SET block_number = 4 WHERE block_number = 3",
        "UPDATE via_wallets SET address = 'invalid' WHERE role = 'Bridge'",
        "UPDATE history_blocks SET effect_hash = NULL WHERE deposits > 0",
        "DELETE FROM history_blocks WHERE height = 2",
        "DELETE FROM history_blocks",
        "UPDATE history_blocks SET parent_hash = hash WHERE height = 3",
        "UPDATE history_blocks SET height = 4 WHERE height = 3",
        "INSERT INTO history_blocks (height, hash, parent_hash) SELECT 4, parent_hash, hash
         FROM history_blocks WHERE height = 3",
        "INSERT INTO deposits SELECT 9, '\\x99', 9, sender, receiver, value, calldata, '\\x99', created_at
         FROM deposits LIMIT 1",
    ] {
        for replaced in [false, true] {
            let (fixture, source, _) = Fixture::two_deposits().await?;
            if replaced {
                source.lock().unwrap().block(3, 1, vec![]);
            }
            assert!(fixture.execute(damage).await? > 0, "{damage}");
            let damaged = fixture.deposits().await?;
            fixture.assert_kept(&damaged, DIFFERS).await.context(damage)?;
            if replaced {
                // A running reader gets there without a restart.
                assert_error(fixture.poll().await.context(damage), DIFFERS);
            }
            // The operator can always choose to scan again.
            fixture.open(true).await?;
            fixture.scan(&[3]).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_earlier_dependency_must_still_belong_to_the_saved_path() -> anyhow::Result<()> {
    // At 3 the checkpoint no longer records the proposal that affected the approval at 2.
    for damage in
        ["required_hash = hash", "required_height=NULL, required_hash=NULL", "effect_hash = NULL"]
    {
        for replaced in [false, true] {
            let (fixture, source) = Fixture::late_proposal(3).await?;
            fixture.scan(&[3]).await?;
            let original = fixture.deposits().await?;
            let update = format!(
                "UPDATE history_blocks SET {damage} WHERE height = 2 AND required_height = 3"
            );
            assert_eq!(fixture.execute(&update).await?, 1);
            if replaced {
                source.lock().unwrap().block(3, 5, vec![]);
            }
            fixture.assert_kept(&original, DIFFERS).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn local_write_times_can_differ_but_a_changed_withdrawal_is_refused() -> anyhow::Result<()> {
    let old = fixture_wallets();
    let fixture = Fixture::new(|chain, wallets| {
        let outputs = payment(chain, &wallets.bridge, &[1, 2]);
        let governance = chain.governance_update(&wallets.governance, &p2wpkh(2));
        chain.block(2, 0, vec![outputs, governance]);
    })
    .await?;
    fixture.scan(&[2]).await?;
    assert_ne!(fixture.reopen_wallets().await?, old);
    let backdate = "UPDATE withdrawals SET created_at = created_at - interval '1 day';
                    UPDATE via_wallets SET created_at = created_at - interval '1 day';";
    fixture.execute(backdate).await?;
    fixture.open(false).await?;
    let changed = "UPDATE withdrawals SET value = value + 1 WHERE vout = 1";
    assert_eq!(fixture.execute(changed).await?, 1);
    fixture.assert_kept(&[], DIFFERS).await
}

/// Undo the ledger migration to get the rows and the durable stop of the reader before it.
#[tokio::test]
async fn a_store_the_earlier_reader_stopped_is_kept_until_an_explicit_reset() -> anyhow::Result<()>
{
    let (fixture, payment) = Fixture::with_deposit().await?;
    let up = include_str!(
        "../../../../../lib/via_indexer_dal/migrations/20261224000000_history_recovery.up.sql"
    );
    let down = include_str!(
        "../../../../../lib/via_indexer_dal/migrations/20261224000000_history_recovery.down.sql"
    );
    fixture.execute("DELETE FROM history_blocks").await?;
    // The older reader would resume, because a downgrade cannot tell that it had stopped.
    let refused = fixture.execute(down).await;
    assert_error(refused, "Restore the backup");
    let keep = "CREATE TEMP TABLE kept AS TABLE indexer_metadata; DELETE FROM indexer_metadata;";
    let stop = "INSERT INTO indexer_metadata SELECT *, TRUE FROM kept;";
    fixture.execute(&format!("{keep} {down} {stop} {up}")).await?;
    fixture.assert_kept(&[payment], DIFFERS).await?;
    fixture.open(true).await?;
    fixture.scan(&[2]).await
}

#[tokio::test]
async fn an_archive_without_the_published_history_is_not_a_fresh_store() -> anyhow::Result<()> {
    let (fixture, _, original) = Fixture::replaced_tip().await?;
    fixture.recover().await?;
    let clear = "TRUNCATE indexer_metadata, history_blocks, via_wallets, deposits, withdrawals";
    fixture.execute(clear).await?;
    assert_error(fixture.open(false).await, "Missing or zero history checkpoint");
    assert_eq!(fixture.checkpoint().await?, 0);
    fixture.open(true).await?;
    assert_eq!(fixture.deposit_ids("archived_deposits").await?, original[1..]);
    Ok(())
}

#[tokio::test]
async fn a_displaced_bootstrap_dependency_has_no_earlier_wallets_to_rescan_from(
) -> anyhow::Result<()> {
    let (mut chain, genesis, wallets) = bootstrapped_chain();
    // The bootstrap covers block 1 but its transaction first appears in block 3.
    let bootstrap = chain.transactions[&genesis.bootstrap_txids[0]].clone();
    chain.block(1, 1, vec![]);
    chain.block(2, 0, vec![]);
    let original = chain.block(3, 0, vec![bootstrap.clone()]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    assert_eq!(fixture.position().await?.through().hash, original);
    source.lock().unwrap().block(3, 1, vec![bootstrap]);
    fixture.assert_kept(&[], "No retained history").await?;
    assert_eq!(fixture.wallets_after(1).await?, wallets);
    // Nothing earlier can be kept, so an explicit reset is the whole recovery.
    fixture.open(true).await?;
    fixture.scan(&[3]).await
}

#[tokio::test]
async fn a_restart_does_not_walk_from_a_late_bootstrap_to_its_start_height() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut chain, genesis, wallets) = bootstrapped_chain();
    let bootstrap = chain.transactions[&genesis.bootstrap_txids[0]].clone();
    for height in 1..30 {
        chain.block(height, 1, vec![]);
    }
    chain.block(30, 1, vec![bootstrap]);
    let headers = Arc::new(AtomicUsize::new(0));
    let count = headers.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, req| {
        if req["method"] == "getblockheader" {
            count.fetch_add(1, Ordering::SeqCst);
        }
        chain.answer(&req)
    })?;
    let fixture = Fixture::start(server, genesis).await?;
    assert!(headers.swap(0, Ordering::SeqCst) >= 29);
    assert_eq!(fixture.reopen_wallets().await?, wallets);
    assert_eq!(headers.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn another_mined_bootstrap_is_refused_and_the_original_still_opens() -> anyhow::Result<()> {
    let (mut chain, genesis, wallets) = bootstrapped_chain();
    let mut other = chain.transactions[&genesis.bootstrap_txids[0]].clone();
    other.lock_time = LockTime::from_consensus(17);
    let id = other.compute_txid().to_string();
    chain.transactions.insert(id.clone(), other.clone());
    chain.block(2, 0, vec![other]);
    let mut fixture = Fixture::start(server(chain)?, genesis).await?;
    let original = std::mem::replace(&mut fixture.genesis.bootstrap_txids[0], id);
    assert_error(fixture.open(false).await, "bootstrap transaction changed");
    fixture.genesis.bootstrap_txids[0] = original;
    assert_eq!(fixture.reopen_wallets().await?, wallets);
    Ok(())
}

#[tokio::test]
async fn a_bootstrap_with_a_redeem_script_can_restart_and_repair() -> anyhow::Result<()> {
    let (mut chain, mut genesis, wallets) = bootstrapped_chain();
    let normalized = genesis.bootstrap_txids[0].clone();
    let mut bootstrap = chain.transactions.remove(&normalized).unwrap();
    // A wrapped witness input includes the redeem script in the Bitcoin transaction ID.
    bootstrap.input[1].script_sig = bitcoin::script::Builder::new()
        .push_slice(bitcoin_chain::push(wallets.sequencer.script_pubkey().as_bytes()))
        .into_script();
    let id = bootstrap.compute_txid().to_string();
    assert_ne!(id, normalized);
    genesis.bootstrap_txids[0] = id.clone();
    chain.transactions.insert(id, bootstrap.clone());
    chain.block(1, 0, vec![bootstrap]);
    chain.block(2, 0, vec![deposit(&wallets.bridge, 12)]);
    let (mut fixture, source) = Fixture::switchable(chain, genesis).await?;
    assert_eq!(fixture.reopen_wallets().await?, wallets);
    fixture.scan(&[2]).await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    source.lock().unwrap().block(2, 1, vec![]);
    fixture.recover().await?;
    assert!(fixture.deposits().await?.is_empty());
    assert_eq!(fixture.reopen_wallets().await?, wallets);
    // The normalized ID alone cannot locate this transaction on Bitcoin.
    fixture.genesis.bootstrap_txids[0] = normalized;
    let error = assert_error(fixture.open(false).await, "Cannot verify Bitcoin bootstrap");
    assert!(matches!(error.downcast_ref(), Some(BitcoinError::Rpc(_))), "{error:#}");
    Ok(())
}
