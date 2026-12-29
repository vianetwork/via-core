use via_btc_client::types::{FullInscriptionMessage, L1ToL2Message};
use via_verifier_dal::{via_transactions_dal::L1ToL2Transaction, Connection, Verifier, VerifierDal};
use via_verifier_types::utils::convert_txid_to_h256;
use zksync_types::l1::via_l1::ViaL1Deposit;

pub(crate) async fn store_deposits(
    storage: &mut Connection<'_, Verifier>,
    messages: &[FullInscriptionMessage],
) -> anyhow::Result<u64> {
    let mut inserted = 0;
    for message in messages {
        if let FullInscriptionMessage::L1ToL2Message(msg) = message {
            let Some(tx) = deposit_record(msg)? else {
                tracing::warn!("Invalid deposit {}", msg.common.tx_id);
                continue;
            };
            inserted += storage.via_transactions_dal().insert_transaction(tx).await?;
        }
    }
    Ok(inserted)
}

fn deposit_record(msg: &L1ToL2Message) -> anyhow::Result<Option<L1ToL2Transaction>> {
    let common = &msg.common;
    let deposit = ViaL1Deposit::try_from(msg)?;
    Ok(deposit.l1_tx().map(|tx| L1ToL2Transaction {
        priority_id: deposit.priority_id().0 as i64,
        tx_id: convert_txid_to_h256(common.tx_id),
        l1_block_number: i64::from(common.block_height),
        receiver: deposit.l2_receiver_address.to_string(),
        value: deposit.amount as i64,
        calldata: deposit.calldata,
        canonical_tx_hash: tx.common_data.canonical_tx_hash,
    }))
}
