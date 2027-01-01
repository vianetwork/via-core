use anyhow::Context;
use via_btc_client::{
    client::Inclusion,
    indexer::BitcoinInscriptionIndexer,
    types::{FullInscriptionMessage, Vote},
};
use via_consensus::consensus::BATCH_FINALIZATION_THRESHOLD;
use zksync_dal::{Connection, Core, CoreDal};

use super::convert_txid_to_h256;
use crate::metrics::{InscriptionStage, ScanProgress};

pub(crate) async fn process_votes(
    storage: &mut Connection<'_, Core>,
    msgs: &[FullInscriptionMessage],
    indexer: &mut BitcoinInscriptionIndexer,
    progress: &mut ScanProgress,
) -> anyhow::Result<()> {
    for msg in msgs {
        let FullInscriptionMessage::ValidatorAttestation(attestation_msg) = msg else {
            continue;
        };
        let proof = &attestation_msg.input.reference_txid;
        let Some(expected) = storage.via_blocks_dal().batch_for_sent_proof(&proof[..]).await?
        else {
            continue;
        };
        // The sender records its confirmation on its own schedule. A vote depends only on Bitcoin.
        // Verifiers skip a vote mined before its proof, so counting one here would split the result.
        let included = indexer
            .client()
            .inclusion(proof)
            .await
            .with_context(|| format!("Locating proof {proof} for a Bitcoin vote"))?;
        // Waiting for a missing proof would also keep the sender from publishing it again.
        let height = attestation_msg.common.block_height;
        if !matches!(included, Inclusion::Mined(block) if block.height <= height) {
            tracing::warn!(%proof, height, ?included, "Skipping a vote mined before its proof");
            continue;
        }
        let Some(l1_batch_number) = indexer.vote_batch_number(proof).await? else {
            continue;
        };
        if i64::from(l1_batch_number.0) != expected {
            tracing::warn!(%proof, ?l1_batch_number, expected, "Vote references a different batch");
            continue;
        }

        let is_ok = matches!(attestation_msg.input.attestation, Vote::Ok);
        let p2wpkh_address = attestation_msg
            .common
            .p2wpkh_address
            .as_ref()
            .context("Validator attestation has no P2WPKH address")?;

        storage
            .via_votes_dal()
            .insert_vote(l1_batch_number.0, &proof[..], &p2wpkh_address.to_string(), is_ok)
            .await?;

        progress.insert(InscriptionStage::Vote, l1_batch_number.0 as usize);
        if storage
            .via_votes_dal()
            .finalize_transaction_if_needed(
                l1_batch_number.0,
                BATCH_FINALIZATION_THRESHOLD,
                indexer.get_number_of_verifiers(),
            )
            .await?
        {
            tracing::info!(
                "Staged finalization for transaction {:?} in batch {:?}",
                convert_txid_to_h256(attestation_msg.common.tx_id),
                l1_batch_number
            );
        }
    }
    Ok(())
}
