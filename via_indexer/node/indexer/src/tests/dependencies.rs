use bitcoin::hashes::{sha256, Hash};

use super::*;

#[tokio::test]
async fn a_conflicting_last_header_rolls_back_the_whole_extension() -> anyhow::Result<()> {
    use via_indexer_dal::via_indexer_dal::{PaymentCounts, HISTORY_OWNER};

    let mut chain = Chain::default();
    for height in 0..=1025 {
        chain.block(height, 0, vec![]);
    }
    let path: Vec<_> = (1..=1025).map(|height| chain.checkpoint(height).block).collect();
    let next = ScanCheckpoint { block: path[0], required: path.last().copied() };
    let pool = ConnectionPool::<Indexer>::test_pool().await;
    let mut storage = pool.connection().await?;
    let opening = chain.checkpoint(0);
    // The second page must link to the end of the first page, never back to the opening.
    sqlx::query("INSERT INTO history_blocks (height, hash, parent_hash) VALUES (1025, $1, $2)")
        .bind(next.through().hash.as_byte_array().as_slice())
        .bind(opening.block.hash.as_byte_array().as_slice())
        .execute(storage.conn())
        .await?;
    let mut tx = HISTORY_OWNER.begin(&mut storage).await?;
    assert_error(
        tx.via_indexer_dal().record_path(opening, next, &path, &[PaymentCounts::default()]).await,
        "conflicts with verified history",
    );
    tx.rollback().await?;
    let remaining: Vec<i64> =
        sqlx::query_scalar("SELECT height FROM history_blocks").fetch_all(storage.conn()).await?;
    assert_eq!(remaining, [1025]);
    Ok(())
}

#[tokio::test]
async fn a_later_approval_extends_the_stored_path_without_rewriting_the_middle(
) -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (chain, genesis) = Chain::late_approvals(&old);
    let canonical = chain.canonical.clone();
    let fixture = Fixture::start(server(chain)?, genesis).await?;
    fixture.scan(&[2]).await?;
    // The approval in block 2 depends on block 9 even though it changes no payments or wallets.
    let bytes =
        [2_i64.to_be_bytes().as_slice(), &9_i64.to_be_bytes(), canonical[&9].as_byte_array()]
            .concat();
    let (digest,): (Vec<u8>,) =
        fixture.row("SELECT effect_hash FROM history_blocks WHERE height = 2").await?;
    assert_eq!(digest, sha256::Hash::hash(&bytes).to_byte_array());
    let mut storage = fixture.pool.connection().await?;
    let middle = "SELECT height, xmin::text FROM history_blocks WHERE height BETWEEN 4 AND 9 ORDER BY height";
    let before: Vec<(i64, String)> = sqlx::query_as(middle).fetch_all(storage.conn()).await?;
    assert_eq!(before.len(), 6);
    fixture.scan(&[3]).await?;
    let after: Vec<(i64, String)> = sqlx::query_as(middle).fetch_all(storage.conn()).await?;
    assert_eq!(before, after);
    let hashes: Vec<(i64, Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT height, hash, parent_hash FROM history_blocks ORDER BY height")
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(hashes.len(), 12);
    for (height, hash, parent) in hashes {
        let height = u32::try_from(height)?;
        assert_eq!(hash, canonical[&height].to_byte_array());
        if height > 1 {
            assert_eq!(parent, canonical[&(height - 1)].to_byte_array());
        }
    }
    assert_eq!(fixture.position().await?.through().hash, canonical[&12]);
    fixture.scan(&[12]).await?;
    assert_eq!(fixture.reopen_wallets().await?, old);
    assert!(!fixture.stopped().await?);
    Ok(())
}

#[tokio::test]
async fn a_replay_opening_keeps_its_later_wallet_dependency() -> anyhow::Result<()> {
    let (chain, genesis) = Chain::late_approvals(&fixture_wallets());
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2, 3, 12]).await?;
    // Replacing the proposal at 12 replays approval 3, retaining approval 2 and its path to 9.
    source.lock().unwrap().block(12, 1, vec![]);
    fixture.open(false).await?;
    fixture.poll().await?;
    fixture.open(false).await?;
    // No successor in the copy can expose a change to the last header.
    let damage =
        "UPDATE via_history_rebuild.history_blocks SET hash = parent_hash WHERE height = 9";
    assert_eq!(fixture.execute(damage).await?, 1);
    fixture.assert_paused("Replay opening lost its wallet dependency", Hold::Retry).await
}

#[tokio::test]
async fn replacing_only_a_late_proposal_rechecks_the_earlier_approval() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(4).await?;
    let saved = fixture.position().await?;
    let required = {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(saved.through().hash).txdata[1].clone();
        chain.block(4, 1, vec![]);
        chain.block(5, 1, vec![proposal])
    };
    fixture.recover().await?;
    let next = fixture.position().await?;
    assert_eq!(next.block, saved.block);
    assert_eq!(next.required, Some(BitcoinBlock { height: 5, hash: required }));
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    let archived: Vec<i64> =
        sqlx::query_scalar("SELECT height FROM archived_blocks ORDER BY height")
            .fetch_all(fixture.pool.connection().await?.conn())
            .await?;
    assert_eq!(archived, [2, 3, 4]);
    fixture.scan(&[5]).await?;
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_second_fork_cannot_exceed_the_limit_during_a_long_wallet_replay() -> anyhow::Result<()> {
    for displaced in [100, 101] {
        let (fixture, source) = Fixture::late_proposal(104).await?;
        fixture.scan(&[102, 104]).await?;
        let old = fixture.position().await?;
        assert!(old.required.is_none());
        let original = fixture.deposits().await?;
        assert_eq!(original.len(), 1);
        let proposal = {
            let mut chain = source.lock().unwrap();
            let proposal = chain.block_by_hash(old.block.hash).txdata[1].clone();
            chain.block(104, 1, vec![proposal.clone()]);
            proposal
        };
        fixture.open(false).await?;
        fixture.poll().await?;
        // Only 104 changed, but the approval at 2 depends on it.
        // The replay therefore starts at 2 and needs more than one batch.
        let plan = "SELECT replay_from FROM history_repairs";
        assert_eq!(fixture.row::<(i64,)>(plan).await?, (2,));
        // The second fork can replace many more blocks while leaving that starting point intact.
        let replacement = {
            let mut chain = source.lock().unwrap();
            for height in (105 - displaced)..104 {
                chain.block(height, 2, vec![]);
            }
            chain.block(104, 2, vec![proposal])
        };
        // Restart with the approval replayed but the payments still in the original history.
        fixture.poll().await?;
        let progress = "SELECT last_indexer_l1_block FROM via_history_rebuild.indexer_metadata";
        assert_eq!(fixture.row::<(i64,)>(progress).await?, (2,));
        assert_eq!(fixture.deposits().await?, original);
        if displaced == 100 {
            fixture.recover().await?;
            assert_eq!(fixture.position().await?, ScanCheckpoint::at(104, replacement));
            let range = "SELECT min(height), max(height) FROM archived_blocks";
            assert_eq!(fixture.row::<(i64, i64)>(range).await?, (2, 104));
            assert!(fixture.deposits().await?.is_empty());
        } else {
            fixture.assert_paused("exceeds the history repair limit", Hold::Dispute).await?;
            assert_eq!(fixture.deposits().await?, original);
            assert_eq!(fixture.saved_block().await?, old.block);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_displaced_proposal_rolls_back_the_replay_batch() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(3).await?;
    let saved = fixture.position().await?;
    fixture.scan(&[3]).await?;
    let old = fixture.deposits().await?;
    fixture.rewind_position(saved).await?;
    fixture.open(false).await?;
    fixture.poll().await?;
    // The final check sees a different block after the scanner wrote the deposit.
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = source.lock().unwrap();
        if request["method"] == "getblockhash" && request["params"][0] == 3 {
            let replacement = chain.block(3, 1, vec![]);
            chain.canonical.insert(3, saved.through().hash);
            return serde_json::json!(replacement);
        }
        chain.answer(&request)
    })?;
    assert_replay_pending(fixture.poll_at(&server.url("replay")).await, saved.through());
    let progress = "SELECT last_indexer_l1_block FROM via_history_rebuild.indexer_metadata";
    assert_eq!(fixture.row::<(i64,)>(progress).await?, (2,));
    assert!(fixture.deposit_ids("via_history_rebuild.deposits").await?.is_empty());
    assert!(fixture.stopped().await?);
    assert_eq!(fixture.deposits().await?, old);
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, old);
    Ok(())
}

#[tokio::test]
async fn a_later_header_only_blocks_publication_if_it_was_processed() -> anyhow::Result<()> {
    for processed in [false, true] {
        let (fixture, _) = Fixture::late_proposal(5).await?;
        let saved = fixture.position().await?;
        let mut store = fixture.pool.connection().await?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE headers AS SELECT * FROM history_blocks;
             DELETE FROM history_blocks;",
        )
        .execute(store.conn())
        .await?;
        fixture.open(false).await?;
        sqlx::query("INSERT INTO history_blocks SELECT * FROM headers")
            .execute(store.conn())
            .await?;
        if processed {
            // Even a scan of an empty block would put the restored ledger ahead of this plan.
            sqlx::query("UPDATE history_blocks SET deposits = 0, withdrawals = 0, wallets = 0 WHERE height = 3")
                .execute(store.conn())
                .await?;
            fixture.assert_paused("history beyond the replay target", Hold::Dispute).await?;
        } else {
            fixture.recover().await?;
            assert_eq!(fixture.position().await?, saved);
        }
    }
    Ok(())
}

#[tokio::test]
async fn restoring_a_checkpoint_also_compares_its_later_wallet_evidence() -> anyhow::Result<()> {
    let (fixture, _) = Fixture::late_proposal(5).await?;
    let saved = fixture.position().await?;
    fixture.scan(&[5]).await?;
    fixture.rewind_position(saved).await?;
    fixture.open(false).await?;
    assert!(fixture.stopped().await?);
    fixture.execute("UPDATE history_blocks SET parent_hash = hash WHERE height = 4").await?;
    fixture.assert_paused("stored Bitcoin ancestry", Hold::Dispute).await
}
