use bitcoin::hashes::{sha256, Hash};

use super::*;

#[tokio::test]
async fn a_conflicting_last_header_rolls_back_the_whole_extension() -> anyhow::Result<()> {
    use via_indexer_dal::via_indexer_dal::PaymentCounts;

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
    Ok(())
}

#[tokio::test]
async fn a_replay_opening_keeps_its_later_wallet_dependency() -> anyhow::Result<()> {
    let (chain, genesis) = Chain::late_approvals(&fixture_wallets());
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2, 3, 12]).await?;
    // Replacing the proposal at 12 rescans approval 3, retaining approval 2 and its path to 9.
    {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(chain.canonical[&12]).txdata[1].clone();
        chain.block(12, 1, vec![]);
        chain.block(13, 1, vec![proposal]);
    }
    // The rescan of 3 ends that batch, and the same poll goes on to the visible height.
    fixture.recover().await?;
    let sql = "SELECT required_height, (SELECT min(height) FROM archived_blocks), anchor_height
               FROM history_blocks, history_repairs WHERE height = 2";
    assert_eq!(fixture.row::<(i64, i64, i64)>(sql).await?, (9, 3, 2));
    assert_eq!(fixture.checkpoint().await?, 12);
    fixture.open(false).await
}

/// The reader is still at 3, so blocks 4 to 9 are only evidence for the approval at 2.
#[tokio::test]
async fn a_repair_keeps_unread_headers_that_an_earlier_approval_needs() -> anyhow::Result<()> {
    let (chain, genesis) = Chain::late_approvals(&fixture_wallets());
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2, 3]).await?;
    let late = fixture.position().await?.through();
    remine_proposal(&mut source.lock().unwrap(), late, 1);
    fixture.poll().await?;
    assert_eq!(fixture.checkpoint().await?, 3);
    // Startup compares every header up to the later proposal with the ledger.
    fixture.open(false).await?;
    fixture.scan(&[12]).await?;
    fixture.open(false).await
}

#[tokio::test]
async fn replacing_only_a_late_proposal_rechecks_the_earlier_approval() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(4).await?;
    let saved = fixture.position().await?;
    source.lock().unwrap().block(4, 1, vec![]);
    // Nobody can decide the approval again until the new branch mines the proposal.
    assert_retry(fixture.poll().await, "Transaction has no block inclusion");
    assert_eq!(fixture.position().await?, saved);
    let required = {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(saved.through().hash).txdata[1].clone();
        chain.block(5, 1, vec![proposal])
    };
    fixture.recover().await?;
    let next = fixture.position().await?;
    assert_eq!(next.block, saved.block);
    assert_eq!(next.required, Some(BitcoinBlock { height: 5, hash: required }));
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    let archived = "SELECT ARRAY(SELECT height FROM archived_blocks ORDER BY height)";
    assert_eq!(fixture.row::<(Vec<i64>,)>(archived).await?.0, [2, 3, 4]);
    fixture.scan(&[5]).await?;
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}

/// The new branch also has a block people have not seen, with an approval nobody can verify yet.
#[tokio::test]
async fn an_unverified_approval_above_the_visible_height_cannot_hold_back_a_repair(
) -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (mut chain, genesis, _, approval) = bridge_proposal(&old);
    chain.block(2, 0, vec![]);
    chain.block(3, 0, vec![deposit(&old.bridge, 11)]);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[3]).await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    {
        let mut chain = source.lock().unwrap();
        chain.block(3, 1, vec![]);
        chain.block(4, 1, vec![approval]);
    }
    fixture.scan(&[3]).await?;
    assert!(fixture.deposits().await?.is_empty());
    assert_retry(fixture.poll().await, "Cannot verify bridge proposal");
    assert_eq!(fixture.checkpoint().await?, 3);
    Ok(())
}

#[tokio::test]
async fn a_shorter_replacement_waits_until_it_reaches_the_saved_proposal() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(5).await?;
    let saved = fixture.position().await?;
    let required = {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(saved.through().hash).txdata[1].clone();
        chain.canonical.remove(&5);
        chain.block(3, 1, vec![]);
        BitcoinBlock { height: 4, hash: chain.block(4, 1, vec![proposal]) }
    };
    // The new tip is above the scan position but cannot show what replaced block 5.
    assert_retry(fixture.poll().await, "Bitcoin tip 4 is below 5");
    assert_eq!(fixture.position().await?, saved);
    source.lock().unwrap().block(5, 1, vec![]);
    fixture.poll().await?;
    assert_eq!(fixture.position().await?.required, Some(required));
    Ok(())
}

/// The limit counts displaced blocks, however far back the approval that depends on them is.
#[tokio::test]
async fn one_poll_replaces_100_blocks_and_rescans_103() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(104).await?;
    fixture.scan(&[102, 104]).await?;
    let old = fixture.position().await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    // The approval at 2 depends on 104, so the rescan needs more than one batch.
    let replacement = {
        let mut chain = source.lock().unwrap();
        for height in 5..104 {
            chain.block(height, 2, vec![]);
        }
        remine_proposal(&mut chain, old.block, 2)
    };
    fixture.poll().await?;
    assert_eq!(fixture.position().await?, ScanCheckpoint::at(104, replacement));
    let range = "SELECT min(height), max(height) FROM archived_blocks";
    assert_eq!(fixture.row::<(i64, i64)>(range).await?, (2, 104));
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}
