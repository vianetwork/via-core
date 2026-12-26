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
    fixture.sync_headers(storage).await?;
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

async fn vote(storage: &mut Connection<'_, Verifier>, accepted: bool) -> anyhow::Result<()> {
    let id = storage
        .via_votes_dal()
        .get_first_non_finalized_l1_batch_in_canonical_inscription_chain()
        .await?
        .unwrap();
    let (number, proof, _) = storage
        .via_votes_dal()
        .get_first_not_verified_l1_batch_in_canonical_inscription_chain()
        .await?
        .unwrap();
    for voter in [test_verifier_add_1(), test_verifier_add_2()] {
        storage.via_votes_dal().insert_vote(id, &voter.to_string(), accepted, None).await?;
    }
    storage
        .via_votes_dal()
        .verify_votable_transaction(number, H256::from_slice(&proof), accepted)
        .await?;
    assert_eq!(storage.via_votes_dal().finalize_transaction_if_needed(id, 0.5, 2).await?, accepted);
    Ok(())
}

async fn verify_chain(storage: &mut Connection<'_, Verifier>, expected: u32) -> anyhow::Result<()> {
    let status = storage.via_votes_dal().verify_canonical_chain().await?;
    assert!(status.is_valid && status.has_genesis && status.missing_batches.is_empty());
    assert_eq!(status.max_batch_number, Some(expected));
    assert_eq!(status.total_canonical_batches, i64::from(expected));
    assert_eq!(status.min_batch_number, Some(1));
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
    verify_chain(&mut storage, 1).await
}

#[tokio::test]
async fn bad_parent_cannot_extend_a_pending_or_finalized_chain() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    let result =
        proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1), (3, 3, 0), (4, 4, 3)], false).await;
    assert!(matches!(result, Err(MessageProcessorError::ProofContinuityGap(_))));
    assert!(!storage.via_votes_dal().batch_exists(3).await?);
    verify_chain(&mut storage, 2).await?;
    proofs(&fixture, &mut storage, &[(3, 3, 2), (4, 4, 3), (5, 5, 4)], false).await?;
    verify_chain(&mut storage, 5).await?;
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
    verify_chain(&mut storage, 5).await
}

#[tokio::test]
async fn replacing_a_verified_batch_cannot_orphan_an_executed_upgrade() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1)], false).await?;
    vote(&mut storage, true).await?;
    vote(&mut storage, true).await?;
    let version = via_verifier_types::protocol_version::get_sequencer_version();
    let mut versions = storage.via_protocol_versions_dal();
    versions.save_protocol_version(version, &[1; 32], &[2; 32], &[3; 32], &[4; 32]).await?;
    versions.mark_upgrade_as_executed(&[3; 32]).await?;
    let err = proofs(&fixture, &mut storage, &[(2, 12, 1)], false).await.unwrap_err();
    assert!(err.to_string().contains("executed protocol upgrade"), "{err:#}");
    assert_eq!(
        storage.via_votes_dal().get_last_batch_in_canonical_chain().await?,
        Some((2, H256::repeat_byte(2).as_bytes().to_vec()))
    );
    assert_eq!(storage.via_votes_dal().get_last_finalized_l1_batch().await?, Some(2));
    // Unverified descendants could not have executed that upgrade.
    proofs(&fixture, &mut storage, &[(3, 3, 2), (3, 13, 2)], false).await?;
    verify_chain(&mut storage, 3).await
}

#[tokio::test]
async fn either_parent_rejection_blocks_an_earlier_replacement() -> anyhow::Result<()> {
    let (fixture, mut storage) = proof_store().await?;
    proofs(&fixture, &mut storage, &[(1, 1, 0), (2, 2, 1), (3, 3, 2)], false).await?;
    for (local, finalized) in [(false, None), (true, Some(false)), (true, Some(true))] {
        sqlx::query("UPDATE via_votable_transactions SET l1_batch_status = $1, is_finalized = $2 WHERE l1_batch_number = 1")
            .bind(local)
            .bind(finalized)
            .execute(storage.conn())
            .await?;
        let result = proofs(&fixture, &mut storage, &[(2, 12, 1)], false).await;
        if finalized == Some(true) {
            result?;
            assert!(!storage.via_votes_dal().batch_exists(3).await?);
            return verify_chain(&mut storage, 2).await;
        }
        assert!(matches!(
            result,
            Err(MessageProcessorError::ProofContinuityGap(gap))
                if (gap.expected_batch, gap.observed_batch) == (4, 2)
        ));
        assert!(storage.via_votes_dal().batch_exists(3).await?);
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
        verify_chain(&mut storage, count as u32).await?;
        for accepted in [true, true, false] {
            vote(&mut storage, accepted).await?;
        }
        let error = proofs(&fixture, &mut storage, &[(4, 24, 3)], false).await.unwrap_err();
        let MessageProcessorError::ProofContinuityGap(gap) = error else {
            panic!("Expected a missing canonical parent, got {error}");
        };
        assert_eq!((gap.expected_batch, gap.observed_batch), (3, 4));
        assert_eq!(gap.observed_parent, H256::repeat_byte(3));
        verify_chain(&mut storage, 2).await?;
        proofs(&fixture, &mut storage, &[(3, 13, 2), (4, 14, 13), (5, 15, 14)], false).await?;
        verify_chain(&mut storage, 5).await?;

        let result = proofs(&fixture, &mut storage, &[(4, 24, 3)], false).await;
        assert!(matches!(
            result,
            Err(MessageProcessorError::ProofContinuityGap(gap))
                if (gap.expected_batch, gap.observed_batch) == (6, 4)
        ));
        verify_chain(&mut storage, 5).await?;
        proofs(&fixture, &mut storage, &[(4, 24, 13)], false).await?;
        verify_chain(&mut storage, 4).await?;
    }
    Ok(())
}
