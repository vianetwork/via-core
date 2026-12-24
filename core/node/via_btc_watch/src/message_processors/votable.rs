use anyhow::Context;
use via_btc_client::{
    indexer::BitcoinInscriptionIndexer,
    types::{FullInscriptionMessage, Vote},
};
use via_consensus::consensus::BATCH_FINALIZATION_THRESHOLD;
use zksync_dal::{Connection, Core, CoreDal};

use super::convert_txid_to_h256;
use crate::metrics::{InscriptionStage, METRICS};

pub(crate) async fn process_votes(
    storage: &mut Connection<'_, Core>,
    msgs: &[FullInscriptionMessage],
    indexer: &mut BitcoinInscriptionIndexer,
) -> anyhow::Result<()> {
    for msg in msgs {
        let FullInscriptionMessage::ValidatorAttestation(attestation_msg) = msg else {
            continue;
        };
        let proof = &attestation_msg.input.reference_txid;
        // The sender can confirm a proof during the Bitcoin lookups.
        // Check local confirmation afterwards before retrying or counting the vote.
        let batch = indexer.vote_batch_number(proof).await;
        let Some(expected) = storage.via_blocks_dal().confirmed_batch_for_proof(&proof[..]).await?
        else {
            continue;
        };
        let Some(l1_batch_number) = batch? else {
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

        tracing::info!("New vote found for L1 batch {:?}", l1_batch_number);

        METRICS.inscriptions_processed[&InscriptionStage::Vote].set(l1_batch_number.0 as usize);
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
                "Finalizing transaction with tx_id: {:?} and block number: {:?}",
                convert_txid_to_h256(attestation_msg.common.tx_id),
                l1_batch_number
            );
        }
    }
    Ok(())
}
