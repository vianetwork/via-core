use super::*;
use crate::withdrawal_restart::payment;

mod restores;

/// The first commit is refused while a second reader waits for the lock and Bitcoin changes again.
/// Whoever writes next must agree with the active branch.
#[tokio::test]
async fn competing_readers_follow_the_active_branch_after_a_refused_commit() -> anyhow::Result<()> {
    for returned in [false, true] {
        for deferred in [false, true] {
            let (fixture, source, original) = Fixture::two_deposits().await?;
            let old = source.lock().unwrap().canonical.clone();
            source.lock().unwrap().block(3, 1, vec![]);
            let trigger = if deferred {
                "CONSTRAINT TRIGGER refuse AFTER UPDATE ON indexer_metadata DEFERRABLE INITIALLY DEFERRED"
            } else {
                "TRIGGER refuse BEFORE UPDATE ON indexer_metadata"
            };
            fixture
                .execute(&format!(
                    "CREATE SEQUENCE attempts;
                     CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF nextval('attempts') = 1 THEN
                             PERFORM pg_advisory_xact_lock(762);
                             RAISE EXCEPTION 'writer refused';
                         END IF;
                         RETURN NEW;
                     END $$;
                     CREATE {trigger} FOR EACH ROW EXECUTE FUNCTION refuse()"
                ))
                .await?;
            let mut gate = fixture.pool.connection().await?;
            let mut barrier = gate.start_transaction().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(762)").execute(barrier.conn()).await?;
            let mut storage = fixture.pool.connection().await?;
            let pid: i32 =
                sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(storage.conn()).await?;
            let next = fixture.reader(&fixture.server.url("second"));
            let second = async {
                while !sqlx::query_scalar::<_, bool>("SELECT is_called FROM attempts")
                    .fetch_one(barrier.conn())
                    .await?
                {
                    tokio::task::yield_now().await;
                }
                let step = next.loop_iteration(storage);
                tokio::pin!(step);
                let queued = async {
                    while !sqlx::query_scalar::<_, bool>(
                        "SELECT cardinality(pg_blocking_pids($1)) > 0",
                    )
                    .bind(pid)
                    .fetch_one(barrier.conn())
                    .await?
                    {
                        tokio::task::yield_now().await;
                    }
                    anyhow::Ok(())
                };
                tokio::select! {
                    _ = &mut step => anyhow::bail!("The second reader did not wait"),
                    result = queued => result?,
                }
                if returned {
                    source.lock().unwrap().canonical = old;
                }
                barrier.commit().await?;
                step.await
            };
            let (first, second) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(fixture.poll(), second)
            })
            .await?;
            assert_error(first, "writer refused");
            second?;
            fixture.recover().await?;
            let expected = if returned { &original[..] } else { &original[..1] };
            assert_eq!(fixture.deposits().await?, expected, "returned={returned} {deferred}");
            let archived = if returned { &[][..] } else { &original[1..] };
            assert_eq!(fixture.deposit_ids("archived_deposits").await?, archived);
        }
    }
    Ok(())
}

/// Testnet4 can leave a branch and return to it between two polls or in the middle of one.
#[tokio::test]
async fn a_returning_branch_needs_no_operator() -> anyhow::Result<()> {
    let (fixture, source, original) = Fixture::two_deposits().await?;
    let old = source.lock().unwrap().canonical.clone();
    let replacement = source.lock().unwrap().block(3, 1, vec![]);
    let replaced = source.lock().unwrap().canonical.clone();
    // The replacement disappears once the reader has seen it, after the walk back or when it asks for the body.
    for (method, key, reason) in [
        ("getblockhash", json!(3), "active again"),
        ("getblockheader", json!(replacement), "active again"),
        ("getblock", json!(replacement), "replaced by"),
    ] {
        source.lock().unwrap().canonical.clone_from(&replaced);
        let back = old.clone();
        let server = reply_to(source.clone(), method, key, move |chain, req| {
            let reply = chain.answer(req);
            chain.canonical.clone_from(&back);
            reply
        })?;
        assert_error(fixture.poll_at(&server.url("flip")).await, reason);
        assert_eq!(fixture.deposits().await?, original);
        assert_eq!(fixture.row::<(i64,)>("SELECT count(*) FROM history_repairs").await?, (0,));
    }
    for fork in [2, 3] {
        source.lock().unwrap().block(3, fork, vec![]);
        fixture.poll().await?;
        assert_eq!(fixture.deposits().await?, original[..1]);
        source.lock().unwrap().canonical.clone_from(&old);
        fixture.recover().await?;
        assert_eq!(fixture.deposits().await?, original);
    }
    source.lock().unwrap().block(4, 0, vec![]);
    fixture.scan(&[4]).await
}

/// Bitcoin goes silent after the rescan has staged its first batch.
#[tokio::test]
async fn a_stop_while_bitcoin_is_silent_keeps_the_old_history_and_frees_the_lock(
) -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(4).await?;
    fixture.scan(&[4]).await?;
    let (saved, original) = (fixture.position().await?, fixture.deposits().await?);
    // The approval at 2 depends on 4 and ends the first batch, so only the second one reads 3.
    let unanswered = {
        let mut chain = source.lock().unwrap();
        remine_proposal(&mut chain, saved.block, 2);
        json!(chain.canonical[&3])
    };
    let asked = Arc::new(tokio::sync::Notify::new());
    let (release, silence) = std::sync::mpsc::channel::<()>();
    let (reached, silence) = (asked.clone(), std::sync::Mutex::new(silence));
    let server = BitcoinRpcServer::new(None, true, move |_, req| {
        if req["method"] == "getblock" && req["params"][0] == unanswered {
            reached.notify_one();
            let _ = silence.lock().unwrap().recv();
        }
        source.lock().unwrap().answer(&req)
    })?;
    // The server waits for open requests when it drops, so this must drop first.
    let _release = release;
    let url = fixture.pool.database_url().clone();
    let single = ConnectionPool::<Indexer>::builder(url, 1).build().await?;
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let on_single = |url: String| L1Indexer { pool: single.clone(), ..fixture.reader(&url) };
    let running = tokio::spawn(on_single(server.url("silent")).run(receiver));
    // One Bitcoin attempt can take 15 seconds, so a stop that waits for it cannot pass.
    let limit = Duration::from_secs(8);
    tokio::time::timeout(limit, asked.notified()).await?;
    assert_eq!(fixture.deposits().await?, original);
    stop.send(true)?;
    tokio::time::timeout(limit, running).await???;
    assert_eq!(fixture.position().await?, saved);
    assert_eq!(fixture.deposits().await?, original);
    // Another session needs the lock before the only connection of this pool serves the next reader.
    tokio::time::timeout(limit, fixture.open(false)).await??;
    let next = on_single(fixture.server.url("next"));
    next.loop_iteration(single.connection().await?).await?;
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}

/// One reply can name the shared block as the tip while the replacement stays active.
#[tokio::test]
async fn a_stale_tip_cannot_shorten_the_visible_history() -> anyhow::Result<()> {
    let (fixture, source, original) = Fixture::replaced_tip().await?;
    let server = stale_tip(source, 2)?;
    // Without the tip check a repair that has nothing to scan would repeat forever and hold the lock.
    let url = server.url("stale");
    let poll = tokio::time::timeout(Duration::from_secs(8), fixture.poll_at(&url));
    assert_retry(poll.await?, "Bitcoin tip 2 is below 3");
    assert_eq!(fixture.deposits().await?, original);
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, original[..1]);
    Ok(())
}

#[tokio::test]
async fn a_branch_change_during_the_fork_walk_cannot_rewind() -> anyhow::Result<()> {
    for replace_parent in [false, true] {
        let (fixture, source, original) = Fixture::two_deposits().await?;
        let fork = {
            let mut chain = source.lock().unwrap();
            if replace_parent {
                chain.block(2, 1, vec![]);
            }
            chain.block(3, 1, vec![])
        };
        let server = reply_to(source, "getblockheader", json!(fork), |chain, req| {
            let reply = chain.answer(req);
            chain.block(2, 2, vec![]);
            chain.block(3, 2, vec![]);
            reply
        })?;
        fixture.poll_at(&server.url("walk")).await.unwrap_err();
        assert_eq!(fixture.deposits().await?, original);
        fixture.recover().await?;
        assert!(fixture.deposits().await?.is_empty());
    }
    Ok(())
}

/// The second payment disappears with block 3 and returns in 4 while the reader repairs.
#[tokio::test]
async fn a_payment_moved_by_a_fork_at_the_final_check_is_saved_once() -> anyhow::Result<()> {
    let (fixture, source, original) = Fixture::replaced_tip().await?;
    let first = source.lock().unwrap().canonical[&3];
    let lost = fixture.position().await?.block.hash;
    // The body arrives, then Bitcoin moves to a third branch.
    let server = reply_to(source, "getblock", json!(first), move |chain, req| {
        let reply = chain.answer(req);
        let moved = chain.block_by_hash(lost).txdata.last().unwrap().clone();
        chain.block(3, 2, vec![]);
        chain.block(4, 2, vec![moved]);
        reply
    })?;
    assert_error(fixture.poll_at(&server.url("scan")).await, "replaced by");
    assert_eq!(fixture.deposits().await?, original);
    assert!(fixture.payments("archived_deposits").await?.is_empty());
    fixture.recover().await?;
    fixture.scan(&[4]).await?;
    let [kept, moved] = original;
    assert_eq!(fixture.payments("deposits").await?, [(2, kept), (4, moved.clone())]);
    assert_eq!(fixture.payments("archived_deposits").await?, [(3, moved)]);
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
