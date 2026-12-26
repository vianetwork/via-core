use via_btc_client::client::ROLLBACK_SEARCH_LIMIT;
use via_indexer_dal::via_indexer_dal::Publication;

use super::*;
use crate::withdrawal_restart::payment;

mod restores;

fn switch_after_header(
    source: SharedChain,
    hash: bitcoin::BlockHash,
    switch: impl Fn(&mut Chain) + Send + Sync + 'static,
) -> anyhow::Result<BitcoinRpcServer> {
    let trigger = hash.to_string();
    BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = source.lock().unwrap();
        let reply = chain.answer(&request);
        if request["method"] == "getblockheader" && request["params"][0] == trigger {
            switch(&mut chain);
        }
        reply
    })
}

impl Fixture {
    /// Return the payment IDs in block order so a fork can check exactly which ones survived.
    async fn two_deposits() -> anyhow::Result<(Self, SharedChain, [String; 2])> {
        let (mut chain, genesis, old) = bootstrapped_chain();
        let [first, second] = [10, 11].map(|nonce| deposit(&old.bridge, nonce));
        let ids = [&first, &second].map(|tx| tx.compute_txid().to_string());
        chain.block(2, 0, vec![first]);
        chain.block(3, 0, vec![second]);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[3]).await?;
        assert_eq!(fixture.deposits().await?, ids);
        Ok((fixture, source, ids))
    }

    async fn staged_fork() -> anyhow::Result<(Self, String, String)> {
        let (mut chain, genesis, wallets) = bootstrapped_chain();
        let [first, next] = [10, 11].map(|nonce| deposit(&wallets.bridge, nonce));
        let [old, new] = [&first, &next].map(|tx| tx.compute_txid().to_string());
        chain.block(2, 0, vec![first]);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[2]).await?;
        source.lock().unwrap().block(2, 1, vec![next]);
        fixture.stage_replay().await?;
        Ok((fixture, old, new))
    }

    /// A one-batch fork takes two polls to plan and scan before publication.
    async fn stage_replay(&self) -> anyhow::Result<()> {
        self.open(false).await?;
        self.poll().await?;
        self.poll().await?;
        assert!(self.stopped().await?);
        Ok(())
    }
}

#[tokio::test]
async fn publication_is_atomic_across_a_rejected_commit_and_two_restarts() -> anyhow::Result<()> {
    let (fixture, old, new) = Fixture::staged_fork().await?;
    fixture.reject_commit().await?;
    assert_error(fixture.poll().await, "commit rejected");
    assert_eq!(fixture.deposits().await?, [old.as_str()]);
    assert!(fixture.stopped().await?);
    let counts = "SELECT (SELECT count(*) FROM archived_deposits),
                         (SELECT count(*) FROM via_history_rebuild.deposits),
                         (SELECT count(*) FROM history_repairs WHERE published_at IS NOT NULL)";
    assert_eq!(fixture.row::<(i64, i64, i64)>(counts).await?, (0, 1, 0));
    fixture.allow_commit().await?;
    fixture.recover().await?;
    fixture.recover().await?;
    assert_eq!(fixture.row::<(i64, i64, i64)>(counts).await?, (1, 0, 1));
    assert_eq!(fixture.deposit_ids("archived_deposits").await?, [old]);
    assert_eq!(fixture.deposits().await?, [new]);
    Ok(())
}

#[tokio::test]
async fn publication_excludes_other_writers_and_keeps_the_old_view_until_commit(
) -> anyhow::Result<()> {
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut writer = fixture.pool.connection().await?;
    let mut transaction = HISTORY_OWNER.begin(&mut writer).await?;
    let mut dal = transaction.via_indexer_dal();
    let Some(History::Repair(repair)) = dal.history(MODULE).await? else {
        panic!("missing pending repair")
    };
    let next = dal.replay_position(&repair).await?;
    // Publication must recheck the plan and opening wallets after the Bitcoin request.
    let plan = "replay does not match the stopped repair";
    for (update, reason) in [
        ("UPDATE history_repairs SET stopped = TRUE", plan),
        ("UPDATE history_repairs SET target = target + 1", plan),
        (
            "UPDATE via_history_rebuild.via_wallets SET tx_hash = repeat('f', 64) WHERE role = 'Bridge'",
            "opening does not match the retained branch",
        ),
    ] {
        let mut changed = transaction.start_transaction().await?;
        assert_eq!(sqlx::query(update).execute(changed.conn()).await?.rows_affected(), 1);
        assert_error(
            changed.via_indexer_dal().publish_replay(&repair, next, ROLLBACK_SEARCH_LIMIT).await,
            reason,
        );
        changed.rollback().await?;
    }
    let published =
        transaction.via_indexer_dal().publish_replay(&repair, next, ROLLBACK_SEARCH_LIMIT).await?;
    assert!(matches!(published, Publication::Staged));
    assert_eq!(fixture.deposits().await?, [old]);
    let mut other = fixture.pool.connection().await?;
    // Adapt the sender's blocker check to hold publication until the next writer queues for its checkpoint.
    // https://github.com/vianetwork/via-core/blob/d7612c678a8a06c7cb5357a4839d627e3a7e3999/via_verifier/node/via_btc_sender/src/tests/vote_inscription_test.rs#L152-L171
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(other.conn()).await?;
    let lock = HISTORY_OWNER.begin(&mut other);
    tokio::pin!(lock);
    let blocked = async {
        while !sqlx::query_scalar::<_, bool>("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
            .bind(pid)
            .fetch_one(transaction.conn())
            .await?
        {
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        _ = &mut lock => anyhow::bail!("History writer did not wait for publication"),
        result = tokio::time::timeout(Duration::from_secs(5), blocked) => result??,
    }
    transaction.commit().await?;
    let mut follower = tokio::time::timeout(Duration::from_secs(5), lock).await??;
    assert_eq!(follower.via_indexer_dal().read_checkpoint(MODULE).await?, Some(next));
    follower.commit().await?;
    assert_eq!(fixture.deposits().await?, [new]);
    Ok(())
}

#[tokio::test]
async fn a_stale_snapshot_cannot_take_ownership_after_publication() -> anyhow::Result<()> {
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut connection = fixture.pool.connection().await?;
    let mut stale = connection.start_transaction().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(stale.conn()).await?;
    assert_eq!(deposits_on(stale.conn(), "deposits").await?, [old.as_str()]);

    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [new]);
    assert_eq!(deposits_on(stale.conn(), "deposits").await?, [old]);
    let error = HISTORY_OWNER.acquire(&mut stale).await.unwrap_err().generalize();
    assert!(format!("{error:#}").contains("READ COMMITTED"), "{error:#}");
    stale.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn cached_queries_return_to_visible_history_after_replay_rollback_and_commit(
) -> anyhow::Result<()> {
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut connection = fixture.pool.connection().await?;
    for (setup, session) in
        [("SET search_path TO via_history_rebuild, public", &new), ("RESET search_path", &old)]
    {
        sqlx::query(setup).execute(connection.conn()).await?;
        for commit in [false, true] {
            assert_eq!(deposits_on(connection.conn(), "deposits").await?, [session.as_str()]);
            let mut tx = HISTORY_OWNER.begin(&mut connection).await?;
            let visible = tx.via_indexer_dal().history(MODULE).await?;
            assert!(matches!(visible, Some(History::Repair(_))));
            assert_eq!(deposits_on(tx.conn(), "deposits").await?, [old.as_str()]);
            tx.via_indexer_dal().use_rebuild().await?;
            assert_eq!(deposits_on(tx.conn(), "deposits").await?, [new.as_str()]);
            if commit {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            assert_eq!(deposits_on(connection.conn(), "deposits").await?, [session.as_str()]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_inactive_proposal_proves_displacement_before_a_switch_back() -> anyhow::Result<()> {
    let (mut fixture, source) = Fixture::late_proposal(4).await?;
    let original = source.lock().unwrap().canonical.clone();
    {
        let mut chain = source.lock().unwrap();
        chain.block(3, 1, vec![]);
        chain.block(4, 1, vec![]);
    }
    // Block 2 names a new successor, but the inactive proposal still proves its original parent.
    // Restore the branch before a lookup by height could confirm the change.
    fixture.server = switch_after_header(source, original[&4], move |chain| {
        chain.canonical.clone_from(&original);
    })?;
    fixture.assert_paused("original branch returned", Hold::Retry).await?;
    fixture.assert_stopped_at(2).await
}

#[tokio::test]
async fn a_branch_change_during_the_fork_walk_cannot_seed_a_replay() -> anyhow::Result<()> {
    for (replace_parent, reason) in
        [(false, "History replay anchor changed"), (true, "Checking active Bitcoin ancestry")]
    {
        let (fixture, source, original) = Fixture::two_deposits().await?;
        let previous = source.lock().unwrap().canonical.clone();
        let fork = {
            let mut chain = source.lock().unwrap();
            if replace_parent {
                chain.block(2, 1, vec![]);
            }
            chain.block(3, 1, vec![])
        };
        fixture.open(false).await?;
        let replacement = std::mem::replace(&mut source.lock().unwrap().canonical, previous);
        assert_error(fixture.poll().await, "Saved Bitcoin branch returned");
        source.lock().unwrap().canonical = replacement;
        // The next read must check either the new parent or the retained anchor.
        let server = switch_after_header(source, fork, |chain| {
            chain.block(2, 2, vec![]);
            chain.block(3, 2, vec![]);
        })?;
        assert_error(fixture.poll_at(&server.url("walk")).await, reason);
        assert!(fixture.stopped().await?);
        assert_eq!(fixture.deposits().await?, original);
        let sql = "SELECT replay_from, conflict FROM history_repairs WHERE published_at IS NULL";
        let pending: (Option<i64>, Option<String>) = fixture.row(sql).await?;
        assert_eq!(pending, (None, None));
        fixture.recover().await?;
        assert!(fixture.deposits().await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn a_fork_at_the_final_bitcoin_check_rolls_back_publication() -> anyhow::Result<()> {
    let (fixture, source, original) = Fixture::two_deposits().await?;
    source.lock().unwrap().block(3, 1, vec![]);
    fixture.stage_replay().await?;
    let replacement = deposit(&fixture_wallets().bridge, 13);
    let expected = [original[0].clone(), replacement.compute_txid().to_string()];
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = source.lock().unwrap();
        if request["method"] == "getblockhash" && request["params"][0] == 3 {
            chain.block(3, 2, vec![replacement.clone()]);
        }
        chain.answer(&request)
    })?;
    assert_error(fixture.poll_at(&server.url("publication")).await, "replaced by");
    assert!(fixture.stopped().await?);
    assert_eq!(fixture.deposits().await?, original);
    let sql = "SELECT (SELECT count(*) FROM archived_blocks),
                      (SELECT count(*) FROM via_history_rebuild.history_blocks)";
    assert_eq!(fixture.row::<(i64, i64)>(sql).await?, (0, 1));
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, expected);
    Ok(())
}

#[tokio::test]
async fn a_second_fork_replans_from_the_visible_branch_before_publishing() -> anyhow::Result<()> {
    let (fixture, source, original) = Fixture::two_deposits().await?;
    source.lock().unwrap().block(3, 1, vec![deposit(&fixture_wallets().bridge, 12)]);
    fixture.stage_replay().await?;
    assert_eq!(fixture.deposits().await?, original);
    // The second fork also replaces the block used to seed the first replay.
    {
        let mut next = source.lock().unwrap();
        let block = next.block_by_hash(next.canonical[&2]);
        let first = block.txdata.iter().find(|tx| tx.compute_txid().to_string() == original[0]);
        let first = first.context("Missing original deposit in block 2")?.clone();
        next.block(2, 2, vec![]);
        next.block(3, 2, vec![first]);
    }
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, original[..1]);
    assert_eq!(fixture.deposit_ids("archived_deposits").await?, original);
    Ok(())
}

#[tokio::test]
async fn a_restore_keeps_the_agreed_prefix_with_or_without_a_second_fork() -> anyhow::Result<()> {
    for second_fork in [false, true] {
        let (fixture, source, original) = Fixture::two_deposits().await?;
        let saved = source.lock().unwrap().checkpoint(2);
        fixture.rewind_position(saved).await?;
        if second_fork {
            fixture.open(false).await?;
            fixture.poll().await?;
            assert!(fixture.stopped().await?);
            source.lock().unwrap().block(3, 1, vec![]);
        }
        let expected = if second_fork { &original[..1] } else { &original[..] };
        let recovered = fixture.recover().await;
        assert!(recovered.is_ok(), "second_fork={second_fork} {recovered:?}");
        assert_eq!(fixture.checkpoint().await?, 3, "second_fork={second_fork}");
        assert_eq!(fixture.deposits().await?, expected, "second_fork={second_fork}");
        // The verified prefix is shared by the old and new histories.
        let archived = fixture.deposit_ids("archived_deposits").await?;
        assert_eq!(archived, original[1..], "second_fork={second_fork}");
    }
    Ok(())
}

#[tokio::test]
async fn reordered_deposits_at_the_same_height_match_a_fresh_scan() -> anyhow::Result<()> {
    use zksync_types::l1::priority_id::ViaPriorityOpId;

    async fn rows(fixture: &Fixture) -> anyhow::Result<Vec<(String, i64, Vec<u8>, String)>> {
        Ok(sqlx::query_as(
            "SELECT encode(tx_id, 'hex'), priority_id, canonical_tx_hash, to_jsonb(d)::text
             FROM deposits d ORDER BY tx_id",
        )
        .fetch_all(fixture.pool.connection().await?.conn())
        .await?)
    }

    let (mut chain, genesis, old) = bootstrapped_chain();
    let [a, b] = [10, 11].map(|n| deposit(&old.bridge, n));
    chain.block(2, 0, vec![a.clone(), b.clone()]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2]).await?;
    let original = rows(&fixture).await?;
    let order = [b.compute_txid().to_string(), a.compute_txid().to_string()];
    source.lock().unwrap().block(2, 1, vec![b, a]);
    fixture.recover().await?;
    let replayed = rows(&fixture).await?;
    assert_eq!((original.len(), replayed.len()), (2, 2));
    for ((id, priority, hash, _), (new_id, new_priority, new_hash, _)) in
        original.iter().zip(&replayed)
    {
        assert_eq!(id, new_id);
        assert_ne!(priority, new_priority);
        assert_ne!(hash, new_hash);
        let position = ViaPriorityOpId((*new_priority).try_into()?);
        assert_eq!((position.block_number(), position.vout()), (2, 0));
        assert_eq!(&order[position.tx_index() as usize], new_id);
    }
    let fresh = Fixture::start(fixture.server, fixture.genesis).await?;
    fresh.scan(&[2]).await?;
    assert_eq!(replayed, rows(&fresh).await?);
    Ok(())
}

#[tokio::test]
async fn two_deposit_messages_for_one_transaction_count_as_one_stored_payment() -> anyhow::Result<()>
{
    let fixture = Fixture::new(|chain, wallets| {
        let mut tx = deposit(&wallets.bridge, 10);
        let witness = bitcoin_chain::inscription(
            b"L1ToL2Message",
            vec![vec![8; 20], vec![9; 20], Vec::new()],
        );
        tx.input[0].witness = witness.input[0].witness.clone();
        chain.block(2, 0, vec![tx]);
    })
    .await?;
    fixture.scan(&[2]).await?;
    let sql = "SELECT deposits, receiver FROM history_blocks
               JOIN deposits ON height = block_number WHERE height = 2";
    let row: (i32, String) = fixture.row(sql).await?;
    assert_eq!(row, (1, format!("0x{}", "08".repeat(20))));
    fixture.open(false).await?;
    assert!(!fixture.stopped().await?);
    Ok(())
}

#[tokio::test]
async fn fork_after_rotation_replays_remined_outputs_and_keeps_old_payments() -> anyhow::Result<()>
{
    let old = fixture_wallets();
    let (mut chain, genesis, proposal, approval) = bridge_proposal(&old);
    let first = payment(&mut chain, &old.bridge, &[2, 1]);
    let second = payment(&mut chain, &old.bridge, &[4, 3, 6, 5, 1, 7, 8]);
    let third = payment(&mut chain, &taproot(4), &[9]);
    chain.block(2, 0, vec![first, proposal]);
    chain.block(3, 0, vec![approval, second.clone()]);
    chain.block(4, 0, vec![third]);
    let (fixture, active) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[3, 4]).await?;
    assert_eq!(fixture.wallets_after(4).await?.bridge, taproot(4));
    {
        let mut replacement = active.lock().unwrap();
        replacement.block(3, 17, vec![]);
        replacement.block(4, 17, vec![second]);
    }
    fixture.recover().await?;
    assert_eq!(fixture.wallets_after(4).await?, old);
    assert_eq!(fixture.checkpoint().await?, 4);
    let sql = "SELECT count(*) FILTER (WHERE block_number=2), count(*) FILTER (WHERE block_number=3),
                      count(*) FILTER (WHERE block_number=4), (SELECT count(*) FROM archived_withdrawals)
               FROM withdrawals";
    assert_eq!(fixture.row::<(i64, i64, i64, i64)>(sql).await?, (2, 0, 7, 8));
    fixture.scan(&[4]).await?;
    Ok(())
}

#[tokio::test]
async fn mixed_restore_archives_an_abandoned_wallet_and_both_later_outputs() -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (mut chain, genesis, approval) = mined_bridge_proposal(&old);
    let start = chain.checkpoint(1);
    let outputs = payment(&mut chain, &old.bridge, &[1, 2]);
    chain.block(3, 0, vec![approval, outputs]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[3]).await?;
    assert_eq!(fixture.wallets_after(3).await?.bridge, taproot(4));
    fixture.rewind_position(start).await?;
    source.lock().unwrap().block(3, 1, vec![]);
    fixture.recover().await?;
    assert_eq!(fixture.position().await?, source.lock().unwrap().checkpoint(3));
    assert_eq!(fixture.wallets_after(3).await?, old);
    let sql = "SELECT (SELECT count(*) FROM withdrawals), (SELECT count(*) FROM archived_withdrawals),
                      (SELECT address FROM archived_wallets WHERE role = 'Bridge' AND l1_block_number = 3)";
    assert_eq!(fixture.row::<(i64, i64, String)>(sql).await?, (0, 2, taproot(4).to_string()));
    Ok(())
}

#[tokio::test]
async fn a_hashed_store_without_ancestry_needs_one_verified_rebuild() -> anyhow::Result<()> {
    let (mut fixture, id) = Fixture::with_deposit().await?;
    fixture.execute("DELETE FROM history_blocks").await?;
    // A failed bootstrap leaves a durable stop but no replay for a running reader to advance.
    let txids = std::mem::take(&mut fixture.genesis.bootstrap_txids);
    assert_error(fixture.open(false).await, "Bootstrap transaction not found");
    assert!(fixture.stopped().await?);
    assert_error(fixture.poll().await, "Waiting for history bootstrap before rebuilding");
    fixture.genesis.bootstrap_txids = txids;
    fixture.recover().await?;
    fixture.recover().await?;
    let sql = "SELECT (SELECT count(*) FROM history_blocks),
                      (SELECT count(*) FROM history_repairs), (SELECT count(*) FROM archived_deposits)";
    assert_eq!(fixture.row::<(i64, i64, i64)>(sql).await?, (2, 1, 0));
    assert_eq!(fixture.deposits().await?, [id]);
    Ok(())
}

#[tokio::test]
async fn an_earlier_wallet_disagreement_preserves_both_copies_and_blocks_reset(
) -> anyhow::Result<()> {
    let (fixture, _) = Fixture::with_deposit().await?;
    let mut storage = fixture.pool.connection().await?;
    let old = fixture_wallets().bridge;
    sqlx::query("DELETE FROM history_blocks").execute(storage.conn()).await?;
    sqlx::query("UPDATE via_wallets SET address = $1 WHERE address = $2")
        .bind(taproot(4).to_string())
        .bind(old.to_string())
        .execute(storage.conn())
        .await?;
    let conflict = "conflict (wallets)";
    fixture.assert_paused(conflict, Hold::Dispute).await?;
    for (reset, reason) in [(false, conflict), (true, "History repair is pending")] {
        assert_error(fixture.open(reset).await, reason);
        assert!(fixture.stopped().await?);
        assert_eq!(fixture.wallets_after(1).await?.bridge, taproot(4));
        let kept: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM via_history_rebuild.via_wallets WHERE address = $1)",
        )
        .bind(old.to_string())
        .fetch_one(storage.conn())
        .await?;
        assert!(kept);
    }
    Ok(())
}

#[tokio::test]
async fn a_missing_or_moved_earlier_deposit_keeps_both_histories_for_inspection(
) -> anyhow::Result<()> {
    // Moving the payment keeps the stored total, so only its height gives the change away.
    for (damage, visible) in [
        ("DELETE FROM deposits WHERE block_number >= 2", 0),
        ("UPDATE deposits SET block_number = 3", 1),
    ] {
        let earlier = deposit(&fixture_wallets().bridge, 10);
        let id = earlier.compute_txid().to_string();
        let fixture = Fixture::new(|chain, _| {
            chain.block(2, 0, vec![earlier]);
            chain.block(3, 0, vec![]);
        })
        .await?;
        fixture.scan(&[3]).await?;
        assert_eq!(fixture.execute(damage).await?, 1, "{damage}");
        let reason = "conflict (deposits)";
        fixture.assert_paused(reason, Hold::Dispute).await?;
        assert_eq!(fixture.deposits().await?.len(), visible, "{damage}");
        assert_eq!(fixture.deposit_ids("via_history_rebuild.deposits").await?, [id]);
        assert_error(fixture.open(false).await, reason);
    }
    Ok(())
}
