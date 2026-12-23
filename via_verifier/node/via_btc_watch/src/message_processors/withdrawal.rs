use via_btc_client::types::FullInscriptionMessage;
use via_verifier_dal::{Connection, Verifier, VerifierDal};
use via_verifier_types::withdrawal_observation::{ObservedWithdrawal, WithdrawalInclusion, WithdrawalObservation};

pub(crate) async fn observe_withdrawals(
    storage: &mut Connection<'_, Verifier>,
    msgs: &[FullInscriptionMessage],
) -> anyhow::Result<()> {
    for msg in msgs {
        let FullInscriptionMessage::BridgeWithdrawal(message) = msg else {
            continue;
        };
        let wallet = message
            .input
            .bridge_script_pubkey
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Missing verified withdrawal wallet context"))?;
        let block_hash = message
            .input
            .block_hash
            .ok_or_else(|| anyhow::anyhow!("Missing withdrawal block inclusion"))?;
        let observation = WithdrawalObservation {
            transaction: message.input.transaction.clone(),
            prevouts: message.input.prevouts.clone(),
            withdrawals: message
                .input
                .withdrawals
                .iter()
                .map(|payment| ObservedWithdrawal {
                    vout: payment.vout,
                    reference: payment.l2_meta.l2_id.clone(),
                    script_pubkey: payment.receiver.script_pubkey(),
                    amount: payment.value,
                })
                .collect(),
            inclusion: Some(WithdrawalInclusion {
                block_hash,
                block_height: message.common.block_height,
            }),
        };
        storage
            .via_withdrawal_dal()
            .record_withdrawal_observation(wallet.as_bytes(), &observation)
            .await?;
    }
    Ok(())
}
