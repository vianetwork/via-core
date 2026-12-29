use via_btc_client::types::FullInscriptionMessage;
use zksync_dal::{Connection, Core, CoreDal};
use zksync_types::l1::{via_l1::ViaL1Deposit, L1Tx};

use super::convert_txid_to_h256;

pub(crate) async fn enqueue_deposits(
    storage: &mut Connection<'_, Core>,
    messages: &[FullInscriptionMessage],
) -> anyhow::Result<u64> {
    let deposits = messages.iter().filter_map(|msg| match msg {
        FullInscriptionMessage::L1ToL2Message(deposit) => Some(deposit),
        _ => None,
    });
    let txids: Vec<_> =
        deposits.clone().map(|msg| convert_txid_to_h256(msg.common.tx_id)).collect();
    if txids.is_empty() {
        return Ok(0);
    }

    // Only earlier scans establish replay. An insert cannot decide which messages in this scan count.
    let mut transactions = storage.via_transactions_dal();
    let recorded = transactions.recorded_deposits(&txids).await?;
    let mut queued = 0;
    for (msg, txid) in deposits.zip(txids) {
        if recorded.contains(&txid) {
            tracing::info!("Deposit {txid} already queued");
            continue;
        }
        let deposit = ViaL1Deposit::try_from(msg)?;
        if !deposit.is_valid_deposit() {
            tracing::warn!("Invalid deposit {txid}");
            continue;
        }
        let tx = L1Tx::from(deposit);
        if transactions.insert_transaction_l1(&tx, tx.eth_block(), txid).await? {
            tracing::info!(?txid, priority_id = ?tx.common_data.serial_id, "Staged Bitcoin deposit");
            queued += 1;
        }
    }
    Ok(queued)
}
