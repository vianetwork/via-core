use super::*;

impl Fixture {
    async fn assert_kept(&self, before: &[String], reason: &str, hold: Hold) -> anyhow::Result<()> {
        self.assert_paused(reason, hold).await?;
        assert_eq!(self.deposits().await?, before);
        Ok(())
    }
}

#[tokio::test]
async fn a_missing_or_substituted_replayed_deposit_cannot_replace_the_original(
) -> anyhow::Result<()> {
    for substituted in [false, true] {
        let (fixture, original, replacement) = Fixture::staged_fork().await?;
        assert_ne!(original, replacement);
        fixture.execute("DELETE FROM via_history_rebuild.deposits").await?;
        if substituted {
            // The original payment has the height and count recorded for the replayed one.
            fixture
                .execute("INSERT INTO via_history_rebuild.deposits SELECT * FROM public.deposits")
                .await?;
        }
        let staged = if substituted { vec![original.clone()] } else { vec![] };
        let reason = "replay is incomplete or changed";
        assert_error(fixture.poll().await, reason);
        fixture.assert_paused(reason, Hold::Retry).await?;
        // Replanning after another fork must preserve the changed copy too.
        let mut next = Chain::default();
        next.bootstrap(&fixture_wallets());
        next.block(2, 2, vec![]);
        let alternate = server(next)?;
        assert_error(fixture.poll_at(&alternate.url("second-fork")).await, reason);
        fixture.assert_kept(&[original], reason, Hold::Retry).await?;
        assert_eq!(fixture.deposit_ids("via_history_rebuild.deposits").await?, staged);
    }
    Ok(())
}

#[tokio::test]
async fn same_height_wallet_order_disputes_a_mixed_restore() -> anyhow::Result<()> {
    let (fixture, id) = Fixture::with_deposit().await?;
    fixture.execute("DELETE FROM history_blocks").await?;
    fixture.open(false).await?;
    fixture.poll().await?;
    // A mixed restore can preserve the set of rows while changing which wallet is last.
    fixture.execute(
        "INSERT INTO via_wallets (role, address, tx_hash, l1_block_number)
          SELECT 'Bridge', address, role, 2 FROM via_wallets
          WHERE role IN ('Bridge', 'Sequencer') ORDER BY role;
         INSERT INTO via_history_rebuild.via_wallets (role, address, tx_hash, l1_block_number)
          SELECT role, address, tx_hash, l1_block_number FROM via_wallets
          WHERE l1_block_number = 2 ORDER BY id DESC;
         UPDATE via_history_rebuild.history_blocks b SET wallets = e.wallets, effect_hash = e.effect_hash
          FROM via_history_rebuild.history_effects e WHERE e.height = b.height AND b.height = 2;"
    ).await?;
    let reason = "conflict (wallets)";
    fixture.assert_kept(&[id], reason, Hold::Dispute).await?;
    assert_error(fixture.open(false).await, reason);
    Ok(())
}

#[tokio::test]
async fn replay_uses_only_the_opening_wallets_from_the_retained_branch() -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (mut chain, genesis, approval) = mined_bridge_proposal(&old);
    chain.block(3, 0, vec![approval.clone()]);
    chain.block(4, 0, vec![deposit(&taproot(4), 193)]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[3, 4]).await?;
    let original = fixture.deposits().await?;
    assert_eq!(original.len(), 1);
    let payment = deposit(&taproot(4), 194);
    source.lock().unwrap().block(4, 1, vec![payment.clone()]);
    fixture.open(false).await?;
    fixture.poll().await?;

    let mut store = fixture.pool.connection().await?;
    let restore = "UPDATE via_history_rebuild.via_wallets s
                   SET (address, tx_hash, l1_block_number) = (v.address, v.tx_hash, v.l1_block_number)
                   FROM public.via_wallets v WHERE s.role = v.role AND v.address = $1 AND s.address = $2";
    let reason = "opening does not match the retained branch";
    for (from, to) in [(&taproot(4), &old.bridge), (&old.bridge, &taproot(4))] {
        let changed = sqlx::query(restore)
            .bind(to.to_string())
            .bind(from.to_string())
            .execute(store.conn())
            .await?;
        assert_eq!(changed.rows_affected(), 1);
        if to == &old.bridge {
            assert_error(fixture.poll().await, reason);
            fixture.assert_kept(&original, reason, Hold::Retry).await?;
            // A second fork must not erase a mismatched opening while preparing a new replay.
            {
                let mut next = source.lock().unwrap();
                next.block(3, 2, vec![approval.clone()]);
                next.block(4, 2, vec![payment.clone()]);
            }
            assert_error(fixture.poll().await, reason);
            fixture.assert_kept(&original, reason, Hold::Retry).await?;
        }
    }
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_changed_original_cannot_be_replaced_before_planning_or_publishing() -> anyhow::Result<()>
{
    let reason = "Stopped history is incomplete or changed";
    let opening = "opening does not match the retained branch";
    for staged in [false, true] {
        for (damage, staged_reason) in [
            ("UPDATE deposits SET value = value + 1", reason),
            // Archiving block 3 must not hide a payment moved past the saved tip.
            ("UPDATE deposits SET block_number = 4 WHERE block_number = 3", reason),
            // A running reader checks the copy's opening wallets before publication.
            ("UPDATE via_wallets SET address = 'invalid' WHERE role = 'Bridge'", opening),
        ] {
            let (fixture, source, _) = Fixture::two_deposits().await?;
            let original = fixture.deposits().await?;
            source.lock().unwrap().block(3, 1, vec![]);
            if staged {
                fixture.stage_replay().await?;
            } else {
                fixture.open(false).await?;
            }
            assert!(fixture.execute(damage).await? > 0);
            assert_error(fixture.poll().await, if staged { staged_reason } else { reason });
            fixture.assert_kept(&original, reason, Hold::Retry).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_gap_found_on_startup_leaves_a_durable_stop_on_either_branch() -> anyhow::Result<()> {
    let gap = "DELETE FROM history_blocks WHERE height = 2";
    let parent = "UPDATE history_blocks SET parent_hash = hash WHERE height = 3";
    // The links can look intact even when a height is missing.
    let skipped = "UPDATE history_blocks SET height = 4 WHERE height = 3";
    let reason = "disconnected Bitcoin ancestry";
    // A replaced tip stops history before the audit can save a dispute.
    for (damage, displaced, hold) in [
        (gap, false, Hold::Dispute),
        (gap, true, Hold::Retry),
        (parent, false, Hold::Dispute),
        (skipped, false, Hold::Dispute),
    ] {
        let (fixture, source, _) = Fixture::two_deposits().await?;
        let original = fixture.deposits().await?;
        if displaced {
            source.lock().unwrap().block(3, 1, vec![]);
        }
        assert_eq!(fixture.execute(damage).await?, 1, "{damage}");
        assert_error(fixture.open(false).await, reason);
        assert!(fixture.stopped().await?);
        fixture.assert_kept(&original, reason, hold).await?;
        assert_eq!(fixture.checkpoint().await?, 3);
    }
    Ok(())
}

#[tokio::test]
async fn a_later_restore_cannot_push_a_payment_beyond_the_rebuild_target() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let original = fixture.deposits().await?;
    let saved = source.lock().unwrap().checkpoint(2);
    fixture.rewind_position(saved).await?;
    let mut store = fixture.pool.connection().await?;
    // A store without a ledger starts an independent rebuild through block 2.
    sqlx::raw_sql(
        "CREATE TEMP TABLE later AS SELECT * FROM deposits WHERE block_number = 3;
         DELETE FROM deposits WHERE block_number = 3;
         DELETE FROM history_blocks;",
    )
    .execute(store.conn())
    .await?;
    fixture.open(false).await?;
    fixture.poll().await?;
    // Restoring a newer payment table must not let publication archive a block it never replayed.
    let restored =
        sqlx::query("INSERT INTO deposits SELECT * FROM later").execute(store.conn()).await?;
    assert_eq!(restored.rows_affected(), 1);
    let reason = "history beyond the replay target";
    fixture.assert_kept(&original, reason, Hold::Dispute).await?;
    assert_error(fixture.open(false).await, reason);
    assert_eq!(fixture.deposit_ids("via_history_rebuild.deposits").await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_cutoff_from_a_different_plan_cannot_publish() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(3).await?;
    let required = fixture.position().await?.through();
    fixture.scan(&[3]).await?;
    let original = fixture.deposits().await?;
    {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(required.hash).txdata[1].clone();
        chain.block(3, 5, vec![proposal]);
    }
    fixture.open(false).await?;
    fixture.poll().await?;
    fixture.poll().await?;
    fixture.poll().await?;
    // The approval in block 2 depends on block 3 even though block 2 itself survived.
    let cutoff = "UPDATE history_repairs SET replay_from = 3 WHERE replay_from = 2";
    assert_eq!(fixture.execute(cutoff).await?, 1);
    fixture.assert_kept(&original, "replay does not match the stopped repair", Hold::Retry).await
}

#[tokio::test]
async fn an_earlier_dependency_must_still_belong_to_the_saved_path() -> anyhow::Result<()> {
    // At 3 the checkpoint no longer records the proposal that affected the approval at 2.
    // A replaced tip stops history first, so the lost link fails each attempt without a dispute.
    for (damage, replace_tip, reason, hold) in [
        ("required_hash = hash", false, "disconnected Bitcoin ancestry", Hold::Dispute),
        ("required_height=NULL, required_hash=NULL", true, "incomplete or changed", Hold::Retry),
        ("effect_hash = NULL", false, "stored Bitcoin ancestry", Hold::Dispute),
    ] {
        let (fixture, source) = Fixture::late_proposal(3).await?;
        fixture.scan(&[3]).await?;
        let original = fixture.deposits().await?;
        let update =
            format!("UPDATE history_blocks SET {damage} WHERE height = 2 AND required_height = 3");
        assert_eq!(fixture.execute(&update).await?, 1);
        if replace_tip {
            source.lock().unwrap().block(3, 5, vec![]);
        }
        fixture.assert_kept(&original, reason, hold).await?;
        assert_error(fixture.open(false).await, reason);
    }
    Ok(())
}

#[tokio::test]
async fn an_archive_without_the_published_history_is_not_a_fresh_store() -> anyhow::Result<()> {
    let (fixture, original, _) = Fixture::staged_fork().await?;
    fixture.recover().await?;
    fixture
        .execute("TRUNCATE indexer_metadata, history_blocks, via_wallets, deposits, withdrawals")
        .await?;
    assert_error(fixture.open(false).await, "Missing or zero history checkpoint");
    assert_eq!(fixture.checkpoint().await?, 0);
    fixture.open(true).await?;
    assert_eq!(fixture.deposit_ids("archived_deposits").await?, [original]);
    Ok(())
}

#[tokio::test]
async fn a_replay_without_its_source_is_not_an_empty_database() -> anyhow::Result<()> {
    let (fixture, original) = Fixture::with_deposit().await?;
    fixture
        .execute(
            "INSERT INTO via_history_rebuild.deposits SELECT * FROM public.deposits;
             DELETE FROM deposits; DELETE FROM via_wallets; DELETE FROM history_blocks; DELETE FROM indexer_metadata;",
        )
        .await?;
    for reset in [false, true] {
        assert_error(fixture.open(reset).await, "History repair is pending");
        assert_eq!(fixture.checkpoint().await?, 0);
        assert_eq!(fixture.deposit_ids("via_history_rebuild.deposits").await?, [original.as_str()]);
    }
    Ok(())
}

#[tokio::test]
async fn a_displaced_bootstrap_dependency_has_no_earlier_wallets_to_replay_from(
) -> anyhow::Result<()> {
    let wallets = fixture_wallets();
    let mut chain = Chain::default();
    let genesis = chain.bootstrap(&wallets);
    // The bootstrap covers block 1 but its transaction first appears in block 3.
    let bootstrap = chain.transactions[&genesis.bootstrap_txids[0]].clone();
    chain.block(1, 1, vec![]);
    chain.block(2, 0, vec![]);
    let original = chain.block(3, 0, vec![bootstrap.clone()]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    assert_eq!(fixture.position().await?.through().hash, original);
    source.lock().unwrap().block(3, 1, vec![bootstrap]);
    let reason = "Saved Bitcoin position differs from the stored path";
    fixture.assert_paused(reason, Hold::Retry).await?;
    assert_error(fixture.poll().await, "No retained history");
    assert!(fixture.open(true).await.is_err());
    fixture.assert_kept(&[], reason, Hold::Retry).await?;
    assert_eq!(fixture.wallets_after(1).await?, wallets);
    Ok(())
}

#[tokio::test]
async fn a_bootstrap_replacement_during_restart_survives_a_switch_back() -> anyhow::Result<()> {
    let (mut fixture, source, _) = Fixture::two_deposits().await?;
    let original = fixture.deposits().await?;
    let mut branch = Chain::default();
    let genesis = branch.bootstrap(&fixture_wallets());
    let bootstrap = branch.transactions[&genesis.bootstrap_txids[0]].clone();
    branch.block(1, 1, vec![bootstrap]);
    branch.block(2, 1, vec![]);
    branch.block(3, 1, vec![]);
    // The saved tip is still active on the first read, then the same bootstrap is mined on a different branch.
    let alternate = BitcoinRpcServer::new(None, false, move |_, request| {
        let current = source.lock().unwrap();
        if request["method"] == "getblockheader"
            && request["params"][0] == serde_json::json!(current.canonical[&3])
        {
            return current.answer(&request);
        }
        branch.answer(&request)
    })?;
    let old = std::mem::replace(&mut fixture.server, alternate);
    fixture.reject_commit().await?;
    let failed = fixture.open(false).await.unwrap_err();
    let reason = format!("{failed:#}");
    for expected in ["stop unconfirmed", "Saved Bitcoin position differs", "commit rejected"] {
        assert!(reason.contains(expected), "{reason}");
    }
    assert!(!fixture.stopped().await?);
    fixture.allow_commit().await?;
    assert_error(fixture.open(false).await, "Saved Bitcoin position differs");
    fixture.server = old;
    assert!(fixture.stopped().await?);
    fixture.assert_kept(&original, "Saved Bitcoin position differs", Hold::Dispute).await
}

async fn two_bootstraps(same_block: bool) -> anyhow::Result<(Fixture, String)> {
    let mut chain = Chain::default();
    let genesis = chain.bootstrap(&fixture_wallets());
    let first = chain.transactions[&genesis.bootstrap_txids[0]].clone();
    let mut other = first.clone();
    other.lock_time = LockTime::from_consensus(17);
    let other_id = other.compute_txid().to_string();
    assert_ne!(genesis.bootstrap_txids[0], other_id);
    chain.transactions.insert(other_id.clone(), other.clone());
    if same_block {
        chain.block(1, 0, vec![first, other]);
    } else {
        chain.block(2, 0, vec![other]);
    }
    let (fixture, _) = Fixture::switchable(chain, genesis).await?;
    Ok((fixture, other_id))
}

#[tokio::test]
async fn configuring_another_mined_bootstrap_does_not_stop_the_saved_branch() -> anyhow::Result<()>
{
    let (mut fixture, other_id) = two_bootstraps(false).await?;
    let old = std::mem::replace(&mut fixture.genesis.bootstrap_txids[0], other_id);
    assert_error(fixture.open(false).await, "bootstrap transaction");
    assert!(!fixture.stopped().await?);
    fixture.genesis.bootstrap_txids[0] = old;
    assert_eq!(fixture.reopen_wallets().await?, fixture_wallets());
    Ok(())
}

#[tokio::test]
async fn a_bootstrap_with_a_redeem_script_can_restart_and_repair() -> anyhow::Result<()> {
    let mut chain = Chain::default();
    let wallets = fixture_wallets();
    let mut genesis = chain.bootstrap(&wallets);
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
    assert!(fixture.open(false).await.is_err());
    Ok(())
}

#[tokio::test]
async fn resuming_a_rebuild_checks_the_bootstrap_transaction_and_height() -> anyhow::Result<()> {
    // Both bootstrap transactions share a block and wallets, so only the ID tells them apart.
    let (mut fixture, other_id) = two_bootstraps(true).await?;
    fixture.execute("DELETE FROM history_blocks").await?;
    fixture.open(false).await?;
    let original = std::mem::replace(&mut fixture.genesis.bootstrap_txids[0], other_id);
    assert_error(fixture.open(false).await, "bootstrap transaction");
    assert!(fixture.stopped().await?);
    fixture.genesis.bootstrap_txids[0] = original;

    // The same wallets confirmed at another height cannot continue this replay either.
    let mut later = Chain::default();
    let genesis = later.bootstrap_at(2, &fixture_wallets());
    let moved = Fixture { genesis, server: server(later)?, pool: fixture.pool.clone() };
    assert_error(moved.open(false).await, "bootstrap height changed");
    assert!(fixture.stopped().await?);
    fixture.recover().await
}

#[tokio::test]
async fn the_saved_position_alone_cannot_authorize_a_repair() -> anyhow::Result<()> {
    let stop = "without matching recovery evidence";
    let copy = "replay does not match the stopped repair";
    for (mismatch, reason) in [
        ("UPDATE indexer_metadata SET repair_token = gen_random_uuid()", stop),
        ("UPDATE history_repairs SET repair_token = gen_random_uuid()", stop),
        ("UPDATE via_history_rebuild.indexer_metadata SET repair_token = gen_random_uuid()", copy),
        ("UPDATE indexer_metadata SET repair_token = NULL", stop),
        ("UPDATE indexer_metadata SET last_indexer_l1_hash = repeat('11', 32)", stop),
        ("UPDATE history_repairs SET required_l1_block=3, required_l1_hash=repeat('22', 32)", stop),
        ("UPDATE via_history_rebuild.indexer_metadata SET replay_from = replay_from + 1", copy),
    ] {
        let (fixture, old, new) = Fixture::staged_fork().await?;
        assert_eq!(fixture.execute(mismatch).await?, 1);
        assert_error(fixture.poll().await, reason);
        fixture.assert_kept(&[old], reason, Hold::Retry).await?;
        assert_eq!(fixture.deposit_ids("via_history_rebuild.deposits").await?, [new]);
    }
    Ok(())
}

#[tokio::test]
async fn restored_withdrawal_contents_are_checked_without_local_write_times() -> anyhow::Result<()>
{
    let fixture = Fixture::new(|chain, old| {
        let outputs = payment(chain, &old.bridge, &[1, 2]);
        chain.block(2, 0, vec![outputs]);
    })
    .await?;
    fixture.scan(&[2]).await?;
    fixture
        .execute(
            "UPDATE withdrawals SET created_at = created_at - interval '1 day';
             UPDATE via_wallets SET created_at = created_at - interval '1 day';",
        )
        .await?;
    fixture.open(false).await?;
    assert!(!fixture.stopped().await?);
    let changed = "UPDATE withdrawals SET value = value + 1 WHERE vout = 1";
    assert_eq!(fixture.execute(changed).await?, 1);
    fixture.assert_kept(&[], "conflict (withdrawals)", Hold::Dispute).await
}

#[tokio::test]
async fn a_failed_wallet_query_cannot_undo_a_confirmed_stop() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let original = source.lock().unwrap().canonical.clone();
    fixture
        .execute(
            "ALTER TABLE via_wallets RENAME TO saved_wallets;
             CREATE FUNCTION read_address(value text) RETURNS text LANGUAGE plpgsql STABLE AS $$
             BEGIN RAISE EXCEPTION 'wallet read unavailable'; END $$;
             CREATE VIEW via_wallets AS SELECT id, role, read_address(address)::varchar AS address,
                 tx_hash, l1_block_number FROM saved_wallets;",
        )
        .await?;
    source.lock().unwrap().block(3, 21, vec![]);
    assert_error(fixture.open(false).await, "wallet read unavailable");
    assert!(fixture.stopped().await?);
    source.lock().unwrap().canonical = original;
    fixture
        .execute(
            "ALTER VIEW via_wallets RENAME TO unavailable_wallets;
             ALTER TABLE saved_wallets RENAME TO via_wallets;",
        )
        .await?;
    fixture.assert_paused("original branch returned", Hold::Retry).await
}

#[tokio::test]
async fn missing_checksums_are_not_recreated_from_the_rows_being_checked() -> anyhow::Result<()> {
    let (fixture, original) = Fixture::with_deposit().await?;
    let erased = "UPDATE history_blocks SET effect_hash = NULL WHERE deposits > 0";
    assert_eq!(fixture.execute(erased).await?, 1);
    fixture.assert_kept(&[original], "stored Bitcoin ancestry", Hold::Dispute).await?;
    let copies: (bool, bool) = sqlx::query_as(
        "SELECT original.effect_hash IS NULL, replay.effect_hash IS NOT NULL
         FROM history_blocks original JOIN via_history_rebuild.history_blocks replay USING (height)
         WHERE original.deposits > 0",
    )
    .fetch_one(fixture.pool.connection().await?.conn())
    .await?;
    assert_eq!(copies, (true, true));
    Ok(())
}
