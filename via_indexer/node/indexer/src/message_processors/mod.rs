use via_btc_client::{
    indexer::ScannedBlocks,
    types::{
        BitcoinSecp256k1::hashes::{
            hex::{Case, DisplayHex},
            Hash,
        },
        FullInscriptionMessage, L1ToL2Message,
    },
};
use via_indexer_dal::{
    models::{deposit::Deposit, withdraw::Withdrawal},
    Connection, Indexer, IndexerDal,
};
use zksync_types::l1::via_l1::ViaL1Deposit;

pub(super) async fn store_payments(
    storage: &mut Connection<'_, Indexer>,
    scan: &ScannedBlocks,
) -> anyhow::Result<()> {
    let mut deposits = Vec::new();
    for message in &scan.messages {
        match message {
            FullInscriptionMessage::L1ToL2Message(msg) => {
                let time = scan.block_time(msg.common.block_height)?;
                if let Some(deposit) = create_l1_tx_from_message(time, msg)? {
                    deposits.push(deposit);
                } else {
                    tracing::warn!(txid = %msg.common.tx_id, "Invalid deposit");
                }
            }
            FullInscriptionMessage::BridgeWithdrawal(msg) => {
                let height = msg.common.block_height;
                let timestamp = i64::try_from(scan.block_time(height)?)?;
                for output in &msg.input.withdrawals {
                    storage
                        .via_transactions_dal()
                        .insert_withdraw(Withdrawal {
                            id: output.l2_meta.l2_id.clone(),
                            tx_id: msg.common.tx_id.as_byte_array().to_vec(),
                            vout: output.vout,
                            l2_tx_log_index: i64::from(output.l2_meta.l2_tx_event_index),
                            block_number: i64::from(height),
                            receiver: output.receiver.to_string(),
                            value: i64::try_from(output.value.to_sat())?,
                            timestamp,
                        })
                        .await?;
                }
            }
            _ => {}
        }
    }
    storage.via_transactions_dal().insert_deposit_many(deposits).await?;
    Ok(())
}

fn create_l1_tx_from_message(
    block_time: u64,
    msg: &L1ToL2Message,
) -> anyhow::Result<Option<Deposit>> {
    let deposit = ViaL1Deposit::try_from(msg)?;
    if let Some(l1_tx) = deposit.l1_tx() {
        tracing::info!(
            "Created L1 transaction with serial id {:?} (block {}) with deposit amount {} and tx hash {}",
            l1_tx.common_data.serial_id,
            l1_tx.common_data.eth_block,
            deposit.amount,
            l1_tx.common_data.canonical_tx_hash,
        );

        let sender =
            msg.common.p2wpkh_address.as_ref().map(ToString::to_string).unwrap_or_default();
        let mut tx_id = msg.common.tx_id.to_byte_array();
        tx_id.reverse();
        return Ok(Some(Deposit {
            priority_id: deposit.priority_id().0 as i64,
            tx_id: tx_id.to_vec(),
            sender,
            receiver: format!("0x{}", deposit.l2_receiver_address.0.to_hex_string(Case::Lower)),
            block_number: msg.common.block_height,
            value: deposit.amount as i64,
            calldata: deposit.calldata,
            canonical_tx_hash: l1_tx.common_data.canonical_tx_hash.0.into(),
            block_timestamp: block_time,
        }));
    }
    Ok(None)
}
