use bitcoin::hashes::Hash;
use zksync_types::btc_block::ScanCheckpoint;

use super::*;

impl Fixture {
    pub(super) async fn position(&self) -> anyhow::Result<ScanCheckpoint> {
        Ok(self
            .pool
            .connection()
            .await?
            .via_indexer_dal()
            .read_checkpoint(L1Indexer::module_name())
            .await?
            .unwrap())
    }

    pub(super) async fn rewind_position(&self, saved: ScanCheckpoint) -> anyhow::Result<()> {
        self.pool
            .connection()
            .await?
            .via_indexer_dal()
            .advance_checkpoint(L1Indexer::module_name(), saved, &Default::default())
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_later_approval_extends_the_stored_path_without_rewriting_the_middle(
) -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (chain, genesis) = Chain::late_approvals(&old);
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2]).await?;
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
    let canonical = source.lock().unwrap().canonical.clone();
    for (height, hash, parent) in hashes {
        let height = u32::try_from(height)?;
        assert_eq!(hash, canonical[&height].to_byte_array());
        if height > 1 {
            assert_eq!(parent, canonical[&(height - 1)].to_byte_array());
        }
    }
    assert_eq!(fixture.position().await?.through().hash, canonical[&12]);
    fixture.scan(&[12]).await?;
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, old);
    assert!(!fixture.stopped().await?);
    Ok(())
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
async fn one_replaced_block_can_require_more_than_one_batch_of_replay() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(104).await?;
    fixture.scan(&[102, 104]).await?;
    let original = fixture.position().await?;
    assert!(original.required.is_none());
    let required = {
        let mut chain = source.lock().unwrap();
        let proposal = chain.block_by_hash(original.block.hash).txdata[1].clone();
        chain.block(104, 3, vec![proposal])
    };
    assert_eq!(fixture.deposits().await?.len(), 1);
    fixture.recover().await?;
    assert_eq!(fixture.position().await?, ScanCheckpoint::at(104, required));
    let range: (i64, i64) = sqlx::query_as("SELECT min(height), max(height) FROM archived_blocks")
        .fetch_one(fixture.pool.connection().await?.conn())
        .await?;
    assert_eq!(range, (2, 104));
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_second_fork_cannot_exceed_the_limit_during_a_long_wallet_replay() -> anyhow::Result<()> {
    for displaced in [100, 101] {
        let (fixture, source) = Fixture::late_proposal(104).await?;
        fixture.scan(&[102, 104]).await?;
        let old = fixture.position().await?;
        let original = fixture.deposits().await?;
        let proposal = {
            let mut chain = source.lock().unwrap();
            let proposal = chain.block_by_hash(old.block.hash).txdata[1].clone();
            chain.block(104, 1, vec![proposal.clone()]);
            proposal
        };
        fixture.initializer(false).indexer_wallets().await?;
        fixture.poll().await?;
        // Only 104 changed, but replaying the approval at 2 requires starting at 1.
        // The second fork can replace many more blocks while leaving that starting point intact.
        let replacement = {
            let mut chain = source.lock().unwrap();
            for height in (105 - displaced)..104 {
                chain.block(height, 2, vec![]);
            }
            chain.block(104, 2, vec![proposal])
        };
        if displaced == 100 {
            fixture.recover().await?;
            assert_eq!(fixture.position().await?, ScanCheckpoint::at(104, replacement));
            assert!(fixture.deposits().await?.is_empty());
        } else {
            fixture.assert_dispute("exceeds the history repair limit").await?;
            assert_eq!(fixture.deposits().await?, original);
            assert_eq!(fixture.saved_block().await?, old.block);
        }
    }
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
        fixture.initializer(false).indexer_wallets().await?;
        sqlx::query("INSERT INTO history_blocks SELECT * FROM headers")
            .execute(store.conn())
            .await?;
        if processed {
            // Even a scan of an empty block would put the restored ledger ahead of this plan.
            sqlx::query("UPDATE history_blocks SET deposits = 0, withdrawals = 0, wallets = 0 WHERE height = 3")
                .execute(store.conn())
                .await?;
            fixture.assert_dispute("history beyond the replay target").await?;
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
    fixture.initializer(false).indexer_wallets().await?;
    assert!(fixture.stopped().await?);
    sqlx::query("UPDATE history_blocks SET parent_hash = hash WHERE height = 4")
        .execute(fixture.pool.connection().await?.conn())
        .await?;
    fixture.assert_dispute("stored Bitcoin ancestry").await?;
    Ok(())
}
