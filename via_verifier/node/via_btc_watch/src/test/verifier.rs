use via_btc_client::client::CheckpointStatus;
use via_test_utils::utils::{test_verifier_add_1, test_verifier_add_2};

use super::*;
use crate::message_processors::{MessageProcessorError, process_verifier_messages};

async fn proof_store() -> anyhow::Result<(BitcoinFixture, Connection<'static, Verifier>)> {
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    Ok((BitcoinFixture::new()?, pool.connection().await?))
}

/// Give the processor proofs with their actual source hashes, including duplicate deliveries.
async fn proofs(
    fixture: &BitcoinFixture,
    storage: &mut Connection<'_, Verifier>,
    batches: &[(u32, u8, u8)],
    repeat: bool,
) -> Result<(), MessageProcessorError> {
    let saved = {
        let chain = fixture.chain.lock().unwrap();
        chain.checkpoint(*chain.canonical.keys().max().unwrap())
    };
    for (offset, &(number, hash, parent)) in batches.iter().enumerate() {
        fixture.add_block(
            saved.block.height + 1 + offset as u32,
            Some((number, H256::repeat_byte(hash), H256::repeat_byte(parent))),
        );
    }
    let blocks = {
        let chain = fixture.chain.lock().unwrap();
        chain.canonical.keys().map(|height| chain.checkpoint(*height).block).collect::<Vec<_>>()
    };
    storage.via_l1_block_dal().save_l1_blocks(&blocks).await?;
    let CheckpointStatus::Active(start) = fixture.client.check_checkpoint(saved).await? else {
        panic!("Fixture checkpoint lost its branch");
    };
    let mut indexer =
        BitcoinInscriptionIndexer::new(fixture.client.clone(), Arc::new(fixture.wallets.clone()));
    let scan = indexer
        .scan(
            start,
            saved.block.height + batches.len() as u32,
            via_btc_client::indexer::UpgradeScanMode::Required,
        )
        .await?;
    assert_eq!(scan.messages.len(), batches.len());
    let mut progress = crate::metrics::ScanProgress::new();
    process_verifier_messages(storage, &scan.messages, &mut indexer, &mut progress).await?;
    if repeat {
        process_verifier_messages(storage, &scan.messages, &mut indexer, &mut progress).await?;
    }
    Ok(())
}

async fn cast_votes(storage: &mut Connection<'_, Verifier>, accepted: bool) -> anyhow::Result<i64> {
    let id = storage
        .via_votes_dal()
        .get_first_non_finalized_l1_batch_in_canonical_inscription_chain()
        .await?
        .unwrap();
    for voter in [test_verifier_add_1(), test_verifier_add_2()] {
        storage.via_votes_dal().insert_vote(id, &voter.to_string(), accepted, None).await?;
    }
    Ok(id)
}

async fn record_verdict(
    storage: &mut Connection<'_, Verifier>,
    id: i64,
    approved: bool,
) -> anyhow::Result<bool> {
    let (number, proof, _) = storage
        .via_votes_dal()
        .get_first_not_verified_l1_batch_in_canonical_inscription_chain()
        .await?
        .unwrap();
    storage
        .via_votes_dal()
        .verify_votable_transaction(number, H256::from_slice(&proof), approved)
        .await?;
    Ok(storage.via_votes_dal().finalize_transaction_if_needed(id, 0.66, 2).await?)
}

async fn vote(storage: &mut Connection<'_, Verifier>, accepted: bool) -> anyhow::Result<()> {
    let id = cast_votes(storage, accepted).await?;
    assert_eq!(record_verdict(storage, id, accepted).await?, accepted);
    Ok(())
}

async fn assert_proofs(
    storage: &mut Connection<'_, Verifier>,
    hashes: &[u8],
) -> anyhow::Result<()> {
    // A legacy rejection leaves the rejected branch beside its replacement.
    let stored: Vec<(i64, Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT l1_batch_number, prev_l1_batch_hash, l1_batch_hash
         FROM via_votable_transactions
         WHERE l1_batch_number = 1 OR l1_batch_status IS NOT FALSE
         ORDER BY l1_batch_number",
    )
    .fetch_all(storage.conn())
    .await?;
    // The first hash is the parent of batch one.
    let expected: Vec<_> = (1_i64..)
        .zip(hashes.windows(2))
        .map(|(number, pair)| (number, vec![pair[0]; 32], vec![pair[1]; 32]))
        .collect();
    assert_eq!(stored, expected);
    Ok(())
}

#[tokio::test]
async fn zero_is_skipped_and_replaying_genesis_does_not_duplicate_it() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    proofs(&fixture, &mut storage, &[(0, 0, 0), (1, 1, 0)], true).await?;
    assert!(!storage.via_votes_dal().batch_exists(0).await?);
    assert!(storage.via_votes_dal().batch_exists(1).await?);
    assert_eq!(
        storage
            .via_votes_dal()
            .get_first_non_finalized_l1_batch_in_canonical_inscription_chain()
            .await?,
        Some(1)
    );
    assert_proofs(&mut storage, &[0, 1]).await
}

#[tokio::test]
async fn bad_parent_cannot_extend_a_pending_or_finalized_chain() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    let result =
        proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1), (3, 3, 0), (4, 4, 3)], false).await;
    assert!(matches!(result, Err(MessageProcessorError::ProofContinuityGap(_))));
    assert!(!storage.via_votes_dal().batch_exists(3).await?);
    assert_proofs(&mut storage, &[0, 1, 2]).await?;
    proofs(&fixture, &mut storage, &[(3, 3, 2), (4, 4, 3), (5, 5, 4)], false).await?;
    assert_proofs(&mut storage, &[0, 1, 2, 3, 4, 5]).await?;
    for _ in 1..=5 {
        vote(&mut storage, true).await?;
    }
    assert_eq!(storage.via_votes_dal().get_last_finalized_l1_batch().await?, Some(5));
    assert_eq!(
        storage
            .via_votes_dal()
            .get_first_non_finalized_l1_batch_in_canonical_inscription_chain()
            .await?,
        None
    );
    let result = proofs(&fixture, &mut storage, &[(6, 6, 0), (7, 7, 6)], false).await;
    assert!(matches!(result, Err(MessageProcessorError::ProofContinuityGap(_))));
    assert!(!storage.via_votes_dal().batch_exists(6).await?);
    assert_proofs(&mut storage, &[0, 1, 2, 3, 4, 5]).await
}

#[tokio::test]
async fn a_legacy_upgrade_without_a_batch_still_blocks_an_ambiguous_reset() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1)], false).await?;
    vote(&mut storage, true).await?;
    vote(&mut storage, true).await?;
    let version = via_verifier_types::protocol_version::get_sequencer_version();
    let mut versions = storage.via_protocol_versions_dal();
    versions.save_protocol_version(version, &[1; 32], &[2; 32], &[3; 32], &[4; 32]).await?;
    // Older stores recorded execution without a batch number.
    sqlx::query("UPDATE protocol_versions SET executed = TRUE").execute(storage.conn()).await?;
    let err = proofs(&fixture, &mut storage, &[(2, 12, 1)], false).await.unwrap_err();
    assert!(err.to_string().contains("executed protocol upgrade"), "{err:#}");
    assert_eq!(
        storage.via_votes_dal().get_last_batch_in_canonical_chain().await?,
        Some((2, H256::repeat_byte(2).as_bytes().to_vec()))
    );
    assert_eq!(storage.via_votes_dal().get_last_finalized_l1_batch().await?, Some(2));
    // Unverified descendants could not have executed that upgrade.
    proofs(&fixture, &mut storage, &[(3, 3, 2), (3, 13, 2)], false).await?;
    assert_proofs(&mut storage, &[0, 1, 2, 13]).await
}

#[tokio::test]
async fn replacing_a_batch_rewinds_only_upgrades_in_its_suffix() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1), (3, 3, 2)], false).await?;
    for _ in 1..=3 {
        vote(&mut storage, true).await?;
    }
    let version = via_verifier_types::protocol_version::get_sequencer_version();
    let upgrade = H256::repeat_byte(3);
    let mut versions = storage.via_protocol_versions_dal();
    versions
        .save_protocol_version(version, &[1; 32], &[2; 32], upgrade.as_bytes(), &[4; 32])
        .await?;
    versions.mark_upgrade_as_executed(upgrade, 2).await?;
    proofs(&fixture, &mut storage, &[(3, 13, 2)], false).await?;
    assert_proofs(&mut storage, &[0, 1, 2, 13]).await?;
    assert_eq!(
        storage.via_protocol_versions_dal().latest_protocol_semantic_version().await?,
        Some(version)
    );

    // A discarded scan must restore both the proof and its execution record.
    let mut tx = storage.start_transaction().await?;
    proofs(&fixture, &mut tx, &[(2, 12, 1)], false).await?;
    assert_eq!(
        tx.via_protocol_versions_dal().get_in_progress_upgrade_tx_hash().await?,
        Some(upgrade)
    );
    tx.rollback().await?;
    assert_proofs(&mut storage, &[0, 1, 2, 13]).await?;
    assert_eq!(
        storage.via_protocol_versions_dal().latest_protocol_semantic_version().await?,
        Some(version)
    );
    proofs(&fixture, &mut storage, &[(2, 22, 1)], false).await?;
    assert_proofs(&mut storage, &[0, 1, 22]).await?;
    let mut versions = storage.via_protocol_versions_dal();
    assert_eq!(versions.get_in_progress_upgrade_tx_hash().await?, Some(upgrade));
    assert_eq!(versions.latest_protocol_semantic_version().await?, None);
    Ok(())
}

#[tokio::test]
async fn replacing_a_child_is_independent_of_the_parent_tally() -> anyhow::Result<()> {
    for verify_first in [true, false] {
        let (fixture, mut storage) = proof_store().await?;
        proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1)], false).await?;
        let id = cast_votes(&mut storage, false).await?;
        if verify_first {
            assert!(!record_verdict(&mut storage, id, true).await?);
        }
        proofs(&fixture, &mut storage, &[(2, 12, 1)], false).await?;
        if !verify_first {
            assert!(!record_verdict(&mut storage, id, true).await?);
        }
        assert_proofs(&mut storage, &[0, 1, 12]).await?;
        let mut votes = storage.via_votes_dal();
        assert!(votes
            .get_first_non_finalized_l1_batch_in_canonical_inscription_chain()
            .await?
            .is_none());
        assert!(votes.get_last_finalized_l1_batch().await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn a_legacy_rejection_leaves_a_gap_for_descendants_but_accepts_a_valid_sibling(
) -> anyhow::Result<()> {
    let original = [(1, 1, 0), (2, 2, 1), (3, 3, 2), (4, 4, 3)];
    for count in [3, 4] {
        let (fixture, mut storage) = proof_store().await?;
        proofs(&fixture, &mut storage, &original[..count], false).await?;
        assert_proofs(&mut storage, &[0, 1, 2, 3, 4][..=count]).await?;
        for accepted in [true, true, false] {
            vote(&mut storage, accepted).await?;
        }
        let error = proofs(&fixture, &mut storage, &[(4, 24, 3)], false).await.unwrap_err();
        let MessageProcessorError::ProofContinuityGap(gap) = error else {
            panic!("Expected a missing canonical parent, got {error}");
        };
        assert_eq!((gap.expected_batch, gap.observed_batch), (3, 4));
        assert_eq!(gap.observed_parent, H256::repeat_byte(3));
        assert_eq!(gap.canonical_parent, Some(H256::repeat_byte(2)));
        assert_proofs(&mut storage, &[0, 1, 2]).await?;
        proofs(&fixture, &mut storage, &[(3, 13, 2), (4, 14, 13), (5, 15, 14)], false).await?;
        assert_proofs(&mut storage, &[0, 1, 2, 13, 14, 15]).await?;

        let result = proofs(&fixture, &mut storage, &[(4, 24, 3)], false).await;
        assert!(matches!(
            result,
            Err(MessageProcessorError::ProofContinuityGap(gap))
                if (gap.expected_batch, gap.observed_batch) == (6, 4)
        ));
        assert_proofs(&mut storage, &[0, 1, 2, 13, 14, 15]).await?;
        proofs(&fixture, &mut storage, &[(4, 24, 13)], false).await?;
        assert_proofs(&mut storage, &[0, 1, 2, 13, 24]).await?;
    }
    Ok(())
}
