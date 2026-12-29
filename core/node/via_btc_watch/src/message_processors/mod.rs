use via_btc_client::types::BitcoinTxid;
use zksync_types::H256;

pub(super) use governance_upgrade::process_upgrades;
pub(super) use l1_to_l2::enqueue_deposits;
pub(super) use votable::process_votes;

mod governance_upgrade;
mod l1_to_l2;
mod votable;

fn convert_txid_to_h256(txid: BitcoinTxid) -> H256 {
    let mut hash = H256::from_slice(&txid.as_raw_hash()[..]);
    hash.as_bytes_mut().reverse();
    hash
}
