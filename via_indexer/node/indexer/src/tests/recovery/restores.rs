use super::*;

impl Fixture {
    async fn assert_held(&self, before: &[String]) -> anyhow::Result<()> {
        assert!(self.recover().await.is_err());
        assert!(self.stopped().await?);
        assert_eq!(self.deposits().await?, before);
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM history_repairs WHERE published_at IS NULL),
                    (SELECT count(*) FROM archived_blocks)",
        )
        .fetch_one(self.pool.connection().await?.conn())
        .await?;
        assert_eq!(counts, (1, 0));
        Ok(())
    }
}

#[tokio::test]
async fn a_different_payment_at_the_same_height_cannot_replace_the_replay() -> anyhow::Result<()> {
    let (fixture, original, replacement) = Fixture::staged_fork().await?;
    assert_ne!(original, replacement);
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql(
        "DELETE FROM via_history_rebuild.deposits;
         INSERT INTO via_history_rebuild.deposits SELECT * FROM public.deposits;",
    )
    .execute(store.conn())
    .await?;
    assert!(fixture.poll().await.is_err());
    fixture.assert_held(std::slice::from_ref(&original)).await?;
    // Replanning after another fork must preserve the disputed copy too.
    let mut next = Chain::default();
    next.bootstrap(&fixture_wallets());
    next.block(2, 2, vec![]);
    let alternate = server(next)?;
    let mut running = reader(&fixture.pool, &alternate.url("second-fork"));
    assert!(running.loop_iteration(fixture.pool.connection().await?).await.is_err());
    fixture.assert_held(std::slice::from_ref(&original)).await?;
    let staged: String =
        sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM via_history_rebuild.deposits")
            .fetch_one(store.conn())
            .await?;
    assert_eq!(staged, original);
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
    fixture.initializer(false).indexer_wallets().await?;
    fixture.poll().await?;

    let mut store = fixture.pool.connection().await?;
    let restore = "UPDATE via_history_rebuild.via_wallets s
                   SET (address, tx_hash, l1_block_number) = (v.address, v.tx_hash, v.l1_block_number)
                   FROM public.via_wallets v WHERE s.role = v.role AND v.address = $1 AND s.address = $2";
    for (from, to) in [(&taproot(4), &old.bridge), (&old.bridge, &taproot(4))] {
        let changed = sqlx::query(restore)
            .bind(to.to_string())
            .bind(from.to_string())
            .execute(store.conn())
            .await?;
        assert_eq!(changed.rows_affected(), 1);
        if to == &old.bridge {
            assert!(fixture.poll().await.is_err());
            fixture.assert_held(&original).await?;
            // A second fork must not erase a disputed opening while preparing a new replay.
            {
                let mut next = source.lock().unwrap();
                next.block(3, 2, vec![approval.clone()]);
                next.block(4, 2, vec![payment.clone()]);
            }
            assert!(fixture.poll().await.is_err());
            fixture.assert_held(&original).await?;
        }
    }
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_stopped_fork_cannot_hide_a_mixed_original_by_archiving_it() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let original = fixture.deposits().await?;
    source.lock().unwrap().block(3, 1, vec![]);
    fixture.initializer(false).indexer_wallets().await?;
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql(
        "UPDATE deposits SET value = value + 1 WHERE block_number = 2;
         UPDATE deposits SET block_number = 4 WHERE block_number = 3;",
    )
    .execute(store.conn())
    .await?;
    assert!(fixture.poll().await.is_err());
    fixture.assert_held(&original).await?;
    let later: i64 = sqlx::query_scalar("SELECT max(block_number) FROM deposits")
        .fetch_one(store.conn())
        .await?;
    assert_eq!(later, 4);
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
    fixture.initializer(false).indexer_wallets().await?;
    fixture.poll().await?;
    // Restoring a newer payment table must not let publication archive a block it never replayed.
    let restored =
        sqlx::query("INSERT INTO deposits SELECT * FROM later").execute(store.conn()).await?;
    assert_eq!(restored.rows_affected(), 1);
    fixture.assert_dispute("history beyond the replay target").await?;
    fixture.assert_held(&original).await?;
    let staged: i64 = sqlx::query_scalar("SELECT count(*) FROM via_history_rebuild.deposits")
        .fetch_one(store.conn())
        .await?;
    assert_eq!(staged, 1);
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
    fixture.initializer(false).indexer_wallets().await?;
    fixture.poll().await?;
    fixture.poll().await?;
    fixture.poll().await?;
    // The approval in block 2 depends on block 3 even though block 2 itself survived.
    let changed = sqlx::query("UPDATE history_repairs SET replay_from = 3 WHERE replay_from = 2")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    fixture.assert_held(&original).await
}

#[tokio::test]
async fn an_earlier_dependency_must_still_belong_to_the_saved_path() -> anyhow::Result<()> {
    let (fixture, _) = Fixture::late_proposal(5).await?;
    fixture.scan(&[5]).await?;
    let result = sqlx::query(
        "UPDATE history_blocks SET required_hash = hash WHERE height = 2 AND required_height = 5",
    )
    .execute(fixture.pool.connection().await?.conn())
    .await?;
    assert_eq!(result.rows_affected(), 1);
    fixture.assert_held(&fixture.deposits().await?).await
}

#[tokio::test]
async fn an_archive_without_the_published_history_is_not_a_fresh_store() -> anyhow::Result<()> {
    let (fixture, original, _) = Fixture::staged_fork().await?;
    fixture.recover().await?;
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql("TRUNCATE indexer_metadata, history_blocks, via_wallets, deposits, withdrawals")
        .execute(store.conn())
        .await?;
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("Missing or zero history checkpoint"), "{error:#}");
    let archived: (String, bool) = sqlx::query_as(
        "SELECT encode(tx_id, 'hex'), EXISTS(SELECT 1 FROM indexer_metadata) FROM archived_deposits",
    )
    .fetch_one(store.conn())
    .await?;
    assert_eq!(archived, (original, false));
    Ok(())
}

#[tokio::test]
async fn a_replay_without_its_source_is_not_an_empty_database() -> anyhow::Result<()> {
    let (fixture, original) = Fixture::with_deposit().await?;
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql(
        "INSERT INTO via_history_rebuild.deposits SELECT * FROM public.deposits;
         DELETE FROM deposits; DELETE FROM via_wallets; DELETE FROM history_blocks; DELETE FROM indexer_metadata;",
    )
    .execute(store.conn()).await?;
    for reset in [false, true] {
        assert!(fixture.initializer(reset).indexer_wallets().await.is_err());
        assert_eq!(fixture.checkpoint().await?, 0);
        let kept: String =
            sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM via_history_rebuild.deposits")
                .fetch_one(store.conn())
                .await?;
        assert_eq!(kept, original);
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
    fixture.assert_dispute("Saved Bitcoin position differs from the stored path").await?;
    let error = fixture.poll().await.unwrap_err();
    assert!(format!("{error:#}").contains("No retained history"), "{error:#}");
    assert!(fixture.initializer(true).indexer_wallets().await.is_err());
    fixture.assert_held(&[]).await?;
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
    let failed = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    let reason = format!("{failed:#}");
    for expected in ["stop unconfirmed", "Saved Bitcoin position differs", "commit rejected"] {
        assert!(reason.contains(expected), "{reason}");
    }
    assert!(!fixture.stopped().await?);
    fixture.allow_commit().await?;
    let mismatch = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{mismatch:#}").contains("Saved Bitcoin position differs"));
    fixture.server = old;
    assert!(fixture.stopped().await?);
    fixture.assert_held(&original).await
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
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("bootstrap transaction"), "{error:#}");
    assert!(!fixture.stopped().await?);
    fixture.genesis.bootstrap_txids[0] = old;
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, fixture_wallets());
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
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, wallets);
    fixture.scan(&[2]).await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    source.lock().unwrap().block(2, 1, vec![]);
    fixture.recover().await?;
    assert!(fixture.deposits().await?.is_empty());
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, wallets);
    // The normalized ID alone cannot locate this transaction on Bitcoin.
    fixture.genesis.bootstrap_txids[0] = normalized;
    assert!(fixture.initializer(false).indexer_wallets().await.is_err());
    Ok(())
}

#[tokio::test]
async fn matching_wallets_and_height_do_not_identify_the_bootstrap_transaction(
) -> anyhow::Result<()> {
    let (mut fixture, other_id) = two_bootstraps(true).await?;
    sqlx::query("DELETE FROM history_blocks")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    fixture.initializer(false).indexer_wallets().await?;
    let original = std::mem::replace(&mut fixture.genesis.bootstrap_txids[0], other_id);
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("bootstrap transaction"), "{error:#}");
    assert!(fixture.stopped().await?);
    fixture.genesis.bootstrap_txids[0] = original;
    fixture.recover().await
}

#[tokio::test]
async fn the_saved_position_alone_cannot_authorize_a_repair() -> anyhow::Result<()> {
    for mismatch in [
        "UPDATE indexer_metadata SET repair_token = gen_random_uuid()",
        "UPDATE history_repairs SET repair_token = gen_random_uuid()",
        "UPDATE via_history_rebuild.indexer_metadata SET repair_token = gen_random_uuid()",
        "UPDATE indexer_metadata SET repair_token = NULL",
    ] {
        let (fixture, old, new) = Fixture::staged_fork().await?;
        let mut store = fixture.pool.connection().await?;
        assert_eq!(sqlx::query(mismatch).execute(store.conn()).await?.rows_affected(), 1);
        assert!(fixture.poll().await.is_err(), "{mismatch}");
        fixture.assert_held(&[old]).await?;
        let staged: String =
            sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM via_history_rebuild.deposits")
                .fetch_one(store.conn())
                .await?;
        assert_eq!(staged, new);
    }
    Ok(())
}

#[tokio::test]
async fn the_original_is_checked_again_before_archiving() -> anyhow::Result<()> {
    let (fixture, original, _) = Fixture::staged_fork().await?;
    let mut store = fixture.pool.connection().await?;
    sqlx::query("UPDATE deposits SET value = value + 1").execute(store.conn()).await?;
    assert!(fixture.poll().await.is_err());
    fixture.assert_held(&[original]).await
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
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql(
        "UPDATE withdrawals SET created_at = created_at - interval '1 day';
         UPDATE via_wallets SET created_at = created_at - interval '1 day';",
    )
    .execute(store.conn())
    .await?;
    fixture.initializer(false).indexer_wallets().await?;
    assert!(!fixture.stopped().await?);
    let changed = sqlx::query("UPDATE withdrawals SET value = value + 1 WHERE vout = 1")
        .execute(store.conn())
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    fixture.assert_dispute("withdrawals").await
}

#[tokio::test]
async fn a_failed_wallet_query_cannot_undo_a_confirmed_stop() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let original = source.lock().unwrap().canonical.clone();
    let mut store = fixture.pool.connection().await?;
    sqlx::raw_sql(
        "ALTER TABLE via_wallets RENAME TO saved_wallets;
         CREATE FUNCTION read_address(value text) RETURNS text LANGUAGE plpgsql STABLE AS $$
         BEGIN RAISE EXCEPTION 'wallet read unavailable'; END $$;
         CREATE VIEW via_wallets AS SELECT id, role, read_address(address)::varchar AS address,
             tx_hash, l1_block_number FROM saved_wallets;",
    )
    .execute(store.conn())
    .await?;
    source.lock().unwrap().block(3, 21, vec![]);
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("wallet read unavailable"), "{error:#}");
    assert!(fixture.stopped().await?);
    source.lock().unwrap().canonical = original;
    sqlx::query("ALTER VIEW via_wallets RENAME TO unavailable_wallets")
        .execute(store.conn())
        .await?;
    sqlx::query("ALTER TABLE saved_wallets RENAME TO via_wallets").execute(store.conn()).await?;
    fixture.assert_dispute("original branch returned").await
}

#[tokio::test]
async fn missing_checksums_are_not_recreated_from_the_rows_being_checked() -> anyhow::Result<()> {
    let (fixture, original) = Fixture::with_deposit().await?;
    let mut store = fixture.pool.connection().await?;
    let changed = sqlx::query("UPDATE history_blocks SET effect_hash = NULL WHERE deposits > 0")
        .execute(store.conn())
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    fixture.assert_held(&[original]).await?;
    let copies: (bool, bool) = sqlx::query_as(
        "SELECT original.effect_hash IS NULL, replay.effect_hash IS NOT NULL
         FROM history_blocks original JOIN via_history_rebuild.history_blocks replay USING (height)
         WHERE original.deposits > 0",
    )
    .fetch_one(store.conn())
    .await?;
    assert_eq!(copies, (true, true));
    Ok(())
}
