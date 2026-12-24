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
        let Some(l1_batch_number) = indexer.get_l1_batch_number(msg).await else {
            continue;
        };
        let proof_reveal_txid = &attestation_msg.input.reference_txid[..];

        let is_ok = matches!(attestation_msg.input.attestation, Vote::Ok);

        if !storage
            .via_blocks_dal()
            .l1_batch_proof_tx_exists(i64::from(l1_batch_number.0), proof_reveal_txid)
            .await?
        {
            tracing::warn!(
                "Invalid verifier attestation, reveal txid not found for the l1 batch number: {:?} proof_reveal_txid: {:?}",
                l1_batch_number,
                proof_reveal_txid,
            );
            continue;
        }

        let p2wpkh_address = attestation_msg
            .common
            .p2wpkh_address
            .as_ref()
            .context("Validator attestation has no P2WPKH address")?;

        storage
            .via_votes_dal()
            .insert_vote(l1_batch_number.0, proof_reveal_txid, &p2wpkh_address.to_string(), is_ok)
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
