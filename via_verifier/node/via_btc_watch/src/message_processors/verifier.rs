use anyhow::Context;
use via_btc_client::{
    indexer::BitcoinInscriptionIndexer,
    types::{FullInscriptionMessage, ProofDAReference, Vote},
};
use via_consensus::consensus::BATCH_FINALIZATION_THRESHOLD;
use via_verifier_dal::{Connection, Verifier, VerifierDal};
use via_verifier_types::utils::convert_txid_to_h256;
use zksync_types::H256;

use super::{MessageProcessorError, ProofContinuityGap};
use crate::metrics::{InscriptionStage, ScanProgress};

pub(crate) async fn process_verifier_messages(
    storage: &mut Connection<'_, Verifier>,
    msgs: &[FullInscriptionMessage],
    indexer: &mut BitcoinInscriptionIndexer,
    progress: &mut ScanProgress,
) -> Result<(), MessageProcessorError> {
    // Bitcoin can place a vote before its proof, so each block's votes get a second look after it.
    // Staying within one block gives the same votes for every scan length.
    // The first look keeps Bitcoin order because a vote can decide how a later proof is treated.
    // Storing a vote twice has no effect.
    let mut ordered = Vec::new();
    for msg in msgs {
        match msg {
            FullInscriptionMessage::ProofDAReference(proof) => {
                ordered.push((proof.common.block_height, false, msg));
            }
            FullInscriptionMessage::ValidatorAttestation(vote) => {
                let height = vote.common.block_height;
                ordered.extend([(height, false, msg), (height, true, msg)]);
            }
            _ => {}
        }
    }
    ordered.sort_by_key(|&(height, again, _)| (height, again));
    for (_, _, msg) in ordered {
        match msg {
            FullInscriptionMessage::ProofDAReference(proof) => {
                process_proof(storage, indexer, proof, progress).await?;
            }
            FullInscriptionMessage::ValidatorAttestation(vote) => {
                let hash = vote
                    .common
                    .block_hash
                    .context("ValidatorAttestation is missing its scanned Bitcoin block hash")?;
                let proof = convert_txid_to_h256(vote.input.reference_txid);
                let Some(id) =
                    storage.via_votes_dal().get_votable_transaction_id(proof.as_bytes()).await?
                else {
                    continue;
                };
                let Some(batch) = indexer.vote_batch_number(&vote.input.reference_txid).await?
                else {
                    continue;
                };
                let voter = vote
                    .common
                    .p2wpkh_address
                    .as_ref()
                    .context("Validator attestation has no P2WPKH address")?;
                let mut tx = storage.start_transaction().await?;
                tx.via_votes_dal()
                    .insert_vote(
                        id,
                        &voter.to_string(),
                        matches!(vote.input.attestation, Vote::Ok),
                        Some((vote.common.block_height, hash)),
                    )
                    .await?;
                progress.insert(InscriptionStage::Vote, batch.0 as usize);

                if tx
                    .via_votes_dal()
                    .finalize_transaction_if_needed(
                        id,
                        BATCH_FINALIZATION_THRESHOLD,
                        indexer.get_number_of_verifiers(),
                    )
                    .await?
                {
                    progress.insert(InscriptionStage::Finalized, batch.0 as usize);
                    tracing::info!(
                        "Staged finalization for transaction {:?} in batch {batch:?}",
                        convert_txid_to_h256(vote.common.tx_id)
                    );
                }
                tx.commit().await?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn process_proof(
    storage: &mut Connection<'_, Verifier>,
    indexer: &mut BitcoinInscriptionIndexer,
    proof: &ProofDAReference,
    progress: &mut ScanProgress,
) -> Result<(), MessageProcessorError> {
    let source_hash = proof
        .common
        .block_hash
        .context("ProofDAReference is missing its scanned Bitcoin block hash")?;
    let source_height = proof.common.block_height;
    let proof_txid = convert_txid_to_h256(proof.common.tx_id);
    if storage.via_votes_dal().proof_reveal_tx_exists(proof_txid.as_bytes()).await? {
        tracing::info!("Skipping duplicate proof reveal tx: {proof_txid:?}");
        return Ok(());
    }

    let messages = indexer.parse_transaction(&proof.input.l1_batch_reveal_txid).await?;
    if messages.len() != 1 {
        return Err(anyhow::anyhow!("Invalid pubdata msg length: {}", messages.len()).into());
    }
    let Some(FullInscriptionMessage::L1BatchDAReference(message)) = messages.into_iter().next()
    else {
        return Err(anyhow::anyhow!("Invalid inscription type").into());
    };
    let batch = message.input;
    let number = batch.l1_batch_index.0;
    tracing::info!(
        "Processing ProofDAReference for batch {number} with hash {:?}",
        batch.l1_batch_hash
    );

    if number == 0 {
        tracing::info!("Skipping ProofDAReference for batch zero");
        return Ok(());
    }
    if number == 1 {
        if storage.via_votes_dal().batch_exists(1).await? {
            tracing::info!("Skipping duplicate genesis batch 1");
            return Ok(());
        }
    } else {
        let last = storage.via_votes_dal().get_last_batch_in_canonical_chain().await?;
        // A missing parent pauses the whole scan. A partial batch sequence cannot authorize a vote.
        // ZKsync Era checks priority operations for a gap with an assertion.
        // https://github.com/matter-labs/zksync-era/blob/ff5f519b11cff863edcfa0f75af10fea113806b0/core/node/eth_watch/src/event_processors/priority_ops.rs#L68-L72
        let gap = |expected_batch, canonical_parent| {
            MessageProcessorError::ProofContinuityGap(Box::new(ProofContinuityGap {
                expected_batch,
                canonical_parent,
                observed_batch: number,
                observed_parent: batch.prev_l1_batch_hash,
                proof_txid,
                source_height,
                source_hash,
            }))
        };
        let Some((previous, hash)) = last else {
            return Err(gap(1, None));
        };
        let expected = previous.checked_add(1).context("Bitcoin proof batch number overflow")?;
        if number == expected {
            if hash != batch.prev_l1_batch_hash.0 {
                tracing::info!(
                    "Skipping batch {number} because its parent differs from batch {previous}"
                );
                return Ok(());
            }
        } else {
            // A replacement may reuse an earlier parent. Only that known fork can reset the affected batches.
            if number > expected
                || !storage
                    .via_votes_dal()
                    .get_parent_batch_exists_for_l1_batch(
                        i64::from(number),
                        batch.prev_l1_batch_hash.as_bytes(),
                    )
                    .await?
            {
                let parent: [u8; 32] =
                    hash.try_into().map_err(|_| anyhow::anyhow!("Invalid canonical batch hash"))?;
                return Err(gap(expected, Some(H256::from(parent))));
            }
            tracing::info!(
                "Reverting from batch {number} with parent {}",
                batch.prev_l1_batch_hash
            );
            let keep = i64::from(number - 1);
            let mut tx = storage.start_transaction().await?;
            tx.via_withdrawal_dal().invalidate_withdrawal_batches_from(number).await?;
            tx.via_votes_dal().delete_votable_transactions(keep).await?;
            tx.via_transactions_dal().reset_transactions(keep).await?;
            tx.commit().await?;
            progress.insert(InscriptionStage::Reorg, keep as usize);
        }
    }

    storage
        .via_votes_dal()
        .insert_votable_transaction(
            number,
            batch.l1_batch_hash,
            batch.prev_l1_batch_hash,
            proof.input.da_identifier.clone(),
            proof_txid,
            proof.input.blob_id.clone(),
            proof.input.l1_batch_reveal_txid.to_string(),
            batch.blob_id,
            Some((source_height, source_hash)),
        )
        .await?;
    progress.insert(InscriptionStage::IndexedL1Batch, number as usize);
    Ok(())
}
