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
    via_indexer_dal::PaymentCounts,
    Connection, Indexer, IndexerDal,
};
use zksync_types::{btc_block::ScanCheckpoint, l1::via_l1::ViaL1Deposit};

pub(super) async fn store_payments(
    storage: &mut Connection<'_, Indexer>,
    opening: ScanCheckpoint,
    scan: &ScannedBlocks,
) -> anyhow::Result<()> {
    let first = opening.block.height + 1;
    let mut counts = vec![
        PaymentCounts::default();
        (scan.checkpoint.block.height - opening.block.height) as usize
    ];
    // Two messages can describe one deposit. Only an inserted payment belongs in the count.
    let mut payments = storage.via_transactions_dal();
    for message in &scan.messages {
        match message {
            FullInscriptionMessage::L1ToL2Message(msg) => {
                let time = scan.block_time(msg.common.block_height)?;
                if let Some(deposit) = create_l1_tx_from_message(time, msg)? {
                    let block = &mut counts[(deposit.block_number - first) as usize];
                    block.deposits += i32::from(payments.insert_deposit(deposit).await?);
                } else {
                    tracing::warn!(txid = %msg.common.tx_id, "Invalid deposit");
                }
            }
            FullInscriptionMessage::BridgeWithdrawal(msg) => {
                let height = msg.common.block_height;
                let timestamp = i64::try_from(scan.block_time(height)?)?;
                let block = &mut counts[(height - first) as usize];
                for output in &msg.input.withdrawals {
                    let inserted = payments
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
                    block.withdrawals += i32::from(inserted);
                }
            }
            _ => {}
        }
    }
    storage
        .via_indexer_dal()
        .record_path(opening, scan.checkpoint, &scan.verified, &counts)
        .await?;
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
