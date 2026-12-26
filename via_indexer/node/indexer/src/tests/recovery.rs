use super::*;
use crate::withdrawal_restart::payment;

mod restores;

impl Fixture {
    async fn two_deposits() -> anyhow::Result<(Self, Arc<std::sync::Mutex<Chain>>, Transaction)> {
        let old = fixture_wallets();
        let mut chain = Chain::default();
        let genesis = chain.bootstrap(&old);
        let first = deposit(&old.bridge, 10);
        chain.block(2, 0, vec![first.clone()]);
        chain.block(3, 0, vec![deposit(&old.bridge, 11)]);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[3]).await?;
        Ok((fixture, source, first))
    }

    pub(super) async fn assert_dispute(&self, reason: &str) -> anyhow::Result<()> {
        let error = self.recover().await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert!(self.stopped().await?);
        Ok(())
    }

    async fn staged_fork() -> anyhow::Result<(Self, String, String)> {
        let old = fixture_wallets();
        let mut chain = Chain::default();
        let genesis = chain.bootstrap(&old);
        let first = deposit(&old.bridge, 10);
        let next = deposit(&old.bridge, 11);
        chain.block(2, 0, vec![first.clone()]);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[2]).await?;
        source.lock().unwrap().block(2, 1, vec![next.clone()]);
        fixture.stage_replay().await?;
        Ok((fixture, first.compute_txid().to_string(), next.compute_txid().to_string()))
    }

    /// A one-batch fork takes two polls to plan and scan before publication.
    async fn stage_replay(&self) -> anyhow::Result<()> {
        self.initializer(false).indexer_wallets().await?;
        self.poll().await?;
        self.poll().await?;
        assert!(self.stopped().await?);
        Ok(())
    }

    pub(super) async fn poll(&self) -> anyhow::Result<()> {
        reader(&self.pool, &self.server.url("poll"))
            .loop_iteration(self.pool.connection().await?)
            .await
    }

    pub(super) async fn recover(&self) -> anyhow::Result<()> {
        self.initializer(false).indexer_wallets().await?;
        let mut reader = reader(&self.pool, &self.server.url("recovery"));
        for _ in 0..10 {
            reader.loop_iteration(self.pool.connection().await?).await?;
            if !self.stopped().await? {
                return Ok(());
            }
        }
        anyhow::bail!("History did not complete recovery")
    }

    pub(super) async fn stopped(&self) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT stopped FROM indexer_metadata")
            .fetch_one(self.pool.connection().await?.conn())
            .await?)
    }
}

#[tokio::test]
async fn a_missing_replayed_deposit_cannot_replace_the_original() -> anyhow::Result<()> {
    let (fixture, original, _) = Fixture::staged_fork().await?;
    sqlx::query("DELETE FROM via_history_rebuild.deposits")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    fixture.assert_dispute("incomplete").await?;
    assert_eq!(fixture.deposits().await?, [original]);
    let archived: i64 = sqlx::query_scalar("SELECT count(*) FROM archived_deposits")
        .fetch_one(fixture.pool.connection().await?.conn())
        .await?;
    assert_eq!(archived, 0);
    Ok(())
}

#[tokio::test]
async fn publication_is_atomic_across_a_rejected_commit_and_two_restarts() -> anyhow::Result<()> {
    let (fixture, old, new) = Fixture::staged_fork().await?;
    fixture.reject_commit().await?;
    let error = fixture.poll().await.unwrap_err();
    assert!(format!("{error:#}").contains("commit rejected"), "{error:#}");
    assert_eq!(fixture.deposits().await?, [old.as_str()]);
    assert!(fixture.stopped().await?);
    let mut observer = fixture.pool.connection().await?;
    let counts = "SELECT (SELECT count(*) FROM archived_deposits),
                         (SELECT count(*) FROM via_history_rebuild.deposits),
                         (SELECT count(*) FROM history_repairs WHERE published_at IS NOT NULL)";
    let before: (i64, i64, i64) = sqlx::query_as(counts).fetch_one(observer.conn()).await?;
    assert_eq!(before, (0, 1, 0));
    fixture.allow_commit().await?;
    fixture.recover().await?;
    fixture.recover().await?;
    let after: (i64, i64, i64) = sqlx::query_as(counts).fetch_one(observer.conn()).await?;
    assert_eq!(after, (1, 0, 1));
    let archived: String = sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM archived_deposits")
        .fetch_one(observer.conn())
        .await?;
    assert_eq!(archived, old);
    assert_eq!(fixture.deposits().await?, [new]);
    Ok(())
}

#[tokio::test]
async fn publication_excludes_other_writers_and_keeps_the_old_view_until_commit(
) -> anyhow::Result<()> {
    use via_indexer_dal::via_indexer_dal::{History, HISTORY_OWNER};
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut writer = fixture.pool.connection().await?;
    let mut transaction = HISTORY_OWNER.begin(&mut writer).await?;
    let mut dal = transaction.via_indexer_dal();
    let module = L1Indexer::module_name();
    let Some(History::Repair(repair)) = dal.history(module).await? else {
        panic!("missing pending repair")
    };
    let next = dal.replay_position(&repair).await?;
    dal.publish_replay(&repair, next).await?;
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
    assert_eq!(follower.via_indexer_dal().read_checkpoint(module).await?, Some(next));
    follower.commit().await?;
    assert_eq!(fixture.deposits().await?, [new]);
    Ok(())
}

#[tokio::test]
async fn a_stale_snapshot_cannot_take_ownership_after_publication() -> anyhow::Result<()> {
    use via_indexer_dal::via_indexer_dal::HISTORY_OWNER;
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut connection = fixture.pool.connection().await?;
    let mut stale = connection.start_transaction().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(stale.conn()).await?;
    let query = "SELECT encode(tx_id, 'hex') FROM deposits";
    let before: String = sqlx::query_scalar(query).fetch_one(stale.conn()).await?;
    assert_eq!(before, old);

    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [new]);
    let after: String = sqlx::query_scalar(query).fetch_one(stale.conn()).await?;
    assert_eq!(after, old);
    let error = HISTORY_OWNER.acquire(&mut stale).await.unwrap_err().generalize();
    assert!(format!("{error:#}").contains("READ COMMITTED"), "{error:#}");
    stale.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn cached_queries_return_to_visible_history_after_replay_rollback_and_commit(
) -> anyhow::Result<()> {
    use via_indexer_dal::via_indexer_dal::HISTORY_OWNER;
    let (fixture, old, new) = Fixture::staged_fork().await?;
    let mut connection = fixture.pool.connection().await?;
    let query = "SELECT encode(tx_id, 'hex') FROM deposits";
    for commit in [false, true] {
        let visible: String = sqlx::query_scalar(query).fetch_one(connection.conn()).await?;
        assert_eq!(visible, old);
        let mut tx = HISTORY_OWNER.begin(&mut connection).await?;
        tx.via_indexer_dal().use_rebuild().await?;
        let staged: String = sqlx::query_scalar(query).fetch_one(tx.conn()).await?;
        assert_eq!(staged, new);
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        let visible: String = sqlx::query_scalar(query).fetch_one(connection.conn()).await?;
        assert_eq!(visible, old);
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
    fixture.server = BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = source.lock().unwrap();
        let reply = chain.answer(&request);
        if request["method"] == "getblockheader"
            && reply["height"] == 4
            && reply["confirmations"] == -1
        {
            chain.canonical.clone_from(&original);
        }
        reply
    })?;
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("original branch returned"), "{error:#}");
    assert!(fixture.stopped().await?);
    fixture.assert_stopped_at(2).await
}

#[tokio::test]
async fn a_branch_change_during_the_fork_walk_cannot_seed_a_replay() -> anyhow::Result<()> {
    for (replace_parent, reason) in
        [(false, "History replay anchor changed"), (true, "Checking active Bitcoin ancestry")]
    {
        let (fixture, source, _) = Fixture::two_deposits().await?;
        let original = fixture.deposits().await?;
        let fork = {
            let mut chain = source.lock().unwrap();
            if replace_parent {
                chain.block(2, 1, vec![]);
            }
            chain.block(3, 1, vec![])
        };
        fixture.initializer(false).indexer_wallets().await?;
        // The next read must check either the new parent or the retained anchor.
        let server = BitcoinRpcServer::new(None, false, move |_, request| {
            let mut chain = source.lock().unwrap();
            let reply = chain.answer(&request);
            if request["method"] == "getblockheader" && request["params"][0] == fork.to_string() {
                chain.block(2, 2, vec![]);
                chain.block(3, 2, vec![]);
            }
            reply
        })?;
        let mut running = reader(&fixture.pool, &server.url("walk"));
        let error = running.loop_iteration(fixture.pool.connection().await?).await.unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert!(fixture.stopped().await?);
        assert_eq!(fixture.deposits().await?, original);
        let waiting: bool = sqlx::query_scalar(
            "SELECT replay_from IS NULL AND conflict IS NULL FROM history_repairs WHERE published_at IS NULL",
        )
        .fetch_one(fixture.pool.connection().await?.conn())
        .await?;
        assert!(waiting);
        fixture.recover().await?;
        assert!(fixture.deposits().await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn a_fork_at_the_final_bitcoin_check_rolls_back_publication() -> anyhow::Result<()> {
    let (fixture, source, first) = Fixture::two_deposits().await?;
    let original = fixture.deposits().await?;
    source.lock().unwrap().block(3, 1, vec![]);
    fixture.stage_replay().await?;
    let replacement = deposit(&fixture_wallets().bridge, 13);
    let expected = [first.compute_txid().to_string(), replacement.compute_txid().to_string()];
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = source.lock().unwrap();
        if request["method"] == "getblockhash" && request["params"][0] == 3 {
            chain.block(3, 2, vec![replacement.clone()]);
        }
        chain.answer(&request)
    })?;
    let mut running = reader(&fixture.pool, &server.url("publication"));
    assert!(running.loop_iteration(fixture.pool.connection().await?).await.is_err());
    assert!(fixture.stopped().await?);
    assert_eq!(fixture.deposits().await?, original);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM archived_blocks), (SELECT count(*) FROM via_history_rebuild.history_blocks)",
    )
    .fetch_one(fixture.pool.connection().await?.conn())
    .await?;
    assert_eq!(counts, (0, 1));
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, expected);
    Ok(())
}

#[tokio::test]
async fn a_second_fork_replans_from_the_visible_branch_before_publishing() -> anyhow::Result<()> {
    let (fixture, source, first) = Fixture::two_deposits().await?;
    let original = fixture.deposits().await?;
    source.lock().unwrap().block(3, 1, vec![deposit(&fixture_wallets().bridge, 12)]);
    fixture.stage_replay().await?;
    assert_eq!(fixture.deposits().await?, original);
    // The second fork also replaces the block used to seed the first replay.
    {
        let mut next = source.lock().unwrap();
        next.block(2, 2, vec![]);
        next.block(3, 2, vec![first.clone()]);
    }
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [first.compute_txid().to_string()]);
    let archived: i64 = sqlx::query_scalar("SELECT count(*) FROM archived_deposits")
        .fetch_one(fixture.pool.connection().await?.conn())
        .await?;
    assert_eq!(archived, 2);
    Ok(())
}

#[tokio::test]
async fn a_second_fork_above_the_restored_checkpoint_does_not_change_the_agreed_prefix(
) -> anyhow::Result<()> {
    let (fixture, source, first) = Fixture::two_deposits().await?;
    let saved = source.lock().unwrap().checkpoint(2);
    fixture.rewind_position(saved).await?;
    fixture.initializer(false).indexer_wallets().await?;
    fixture.poll().await?;
    assert!(fixture.stopped().await?);
    source.lock().unwrap().block(3, 1, vec![]);
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [first.compute_txid().to_string()]);
    assert_eq!(fixture.checkpoint().await?, 3);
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

    let old = fixture_wallets();
    let mut chain = Chain::default();
    let genesis = chain.bootstrap(&old);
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
    let fresh = Fixture { pool: ConnectionPool::<Indexer>::test_pool().await, ..fixture };
    fresh.initializer(false).indexer_wallets().await?;
    fresh.scan(&[2]).await?;
    assert_eq!(replayed, rows(&fresh).await?);
    Ok(())
}

#[tokio::test]
async fn moving_a_payment_to_another_height_cannot_hide_behind_the_same_total() -> anyhow::Result<()>
{
    let fixture = Fixture::new(|chain, wallets| {
        chain.block(2, 0, vec![deposit(&wallets.bridge, 10)]);
        chain.block(3, 0, vec![]);
    })
    .await?;
    fixture.scan(&[3]).await?;
    sqlx::query("UPDATE deposits SET block_number = 3")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    fixture.assert_dispute("deposits").await?;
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
    let row: (i32, String) = sqlx::query_as(
        "SELECT deposits, receiver FROM history_blocks JOIN deposits ON height = block_number WHERE height = 2"
    ).fetch_one(fixture.pool.connection().await?.conn()).await?;
    assert_eq!(row, (1, format!("0x{}", "08".repeat(20))));
    fixture.initializer(false).indexer_wallets().await?;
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
    let rows: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE block_number=2), count(*) FILTER (WHERE block_number=3),
                count(*) FILTER (WHERE block_number=4), (SELECT count(*) FROM archived_withdrawals)
         FROM withdrawals",
    )
    .fetch_one(fixture.pool.connection().await?.conn())
    .await?;
    assert_eq!(rows, (2, 0, 7, 8));
    fixture.scan(&[4]).await?;
    Ok(())
}

#[tokio::test]
async fn verified_restore_replaces_only_after_checking_the_saved_payments() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let saved = source.lock().unwrap().checkpoint(2);
    let original = fixture.deposits().await?;
    assert_eq!(original.len(), 2);
    fixture.rewind_position(saved).await?;
    fixture.recover().await?;
    assert_eq!(fixture.checkpoint().await?, 3);
    assert_eq!(fixture.deposits().await?, original);
    let archived: i64 = sqlx::query_scalar("SELECT count(*) FROM archived_deposits")
        .fetch_one(fixture.pool.connection().await?.conn())
        .await?;
    // The verified prefix is shared by the old and new histories.
    assert_eq!(archived, 1);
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
    let rows: (i64, i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM withdrawals), (SELECT count(*) FROM archived_withdrawals),
                EXISTS(SELECT 1 FROM archived_wallets WHERE address = $1 AND l1_block_number = 3)",
    )
    .bind(taproot(4).to_string())
    .fetch_one(fixture.pool.connection().await?.conn())
    .await?;
    assert_eq!(rows, (0, 2, true));
    Ok(())
}

#[tokio::test]
async fn a_hashed_store_without_ancestry_needs_one_verified_rebuild() -> anyhow::Result<()> {
    let (fixture, id) = Fixture::with_deposit().await?;
    let mut storage = fixture.pool.connection().await?;
    sqlx::query("DELETE FROM history_blocks").execute(storage.conn()).await?;
    fixture.recover().await?;
    fixture.recover().await?;
    let rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM history_blocks), (SELECT count(*) FROM history_repairs),
                (SELECT count(*) FROM archived_deposits)",
    )
    .fetch_one(storage.conn())
    .await?;
    assert_eq!(rows, (2, 1, 0));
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
    fixture.assert_dispute("wallets").await?;
    for reset in [false, true] {
        assert!(fixture.initializer(reset).indexer_wallets().await.is_err());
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
async fn resuming_an_independent_rebuild_checks_the_configured_bootstrap() -> anyhow::Result<()> {
    let (fixture, _) = Fixture::with_deposit().await?;
    sqlx::query("DELETE FROM history_blocks")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    fixture.initializer(false).indexer_wallets().await?;
    let mut different = Chain::default();
    let genesis = different.bootstrap_at(2, &fixture_wallets());
    let alternate = server(different)?;
    let other = ViaIndexerStorageInitializer::new(
        fixture.pool.clone(),
        bitcoin_chain::regtest_client(&alternate.url("new-bootstrap")),
        genesis,
        L1Indexer::module_name(),
        false,
    );
    let error = other.indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("bootstrap height changed"), "{error:#}");
    assert!(fixture.stopped().await?);
    fixture.recover().await
}

#[tokio::test]
async fn a_missing_earlier_deposit_keeps_both_histories_for_inspection() -> anyhow::Result<()> {
    let (fixture, id) = Fixture::with_deposit().await?;
    fixture.pool.connection().await?.via_transactions_dal().delete_transactions(2).await?;
    fixture.assert_dispute("deposits").await?;
    assert!(fixture.deposits().await?.is_empty());
    let copy: String =
        sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM via_history_rebuild.deposits")
            .fetch_one(fixture.pool.connection().await?.conn())
            .await?;
    assert_eq!(copy, id);
    assert!(fixture.initializer(false).indexer_wallets().await.is_err());
    Ok(())
}

#[tokio::test]
async fn wallet_read_failure_keeps_a_proved_stop_across_restart() -> anyhow::Result<()> {
    let (fixture, source, _) = Fixture::two_deposits().await?;
    let original = source.lock().unwrap().canonical.clone();
    let mut storage = fixture.pool.connection().await?;
    let bridge = fixture_wallets().bridge.to_string();
    fixture.initializer(false).indexer_wallets().await?;
    assert!(!fixture.stopped().await?);
    sqlx::query("UPDATE via_wallets SET address = 'invalid' WHERE address = $1")
        .bind(&bridge)
        .execute(storage.conn())
        .await?;
    source.lock().unwrap().block(3, 21, vec![]);
    fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(fixture.stopped().await?);
    source.lock().unwrap().canonical = original;
    sqlx::query("UPDATE via_wallets SET address = $1 WHERE address = 'invalid'")
        .bind(bridge)
        .execute(storage.conn())
        .await?;
    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(format!("{error:#}").contains("original branch returned"), "{error:#}");
    assert!(fixture.stopped().await?);
    Ok(())
}
