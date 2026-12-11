use std::sync::Arc;

use anyhow::Context;
use bitcoin::{hashes::Hash, Txid};
use via_btc_client::{
    client::BitcoinClient,
    indexer::BitcoinInscriptionIndexer,
    traits::BitcoinOps,
    types::{
        BitcoinAddress,
        BitcoinSecp256k1::hashes::hex::{Case, DisplayHex},
        FullInscriptionMessage, L1ToL2Message,
    },
};
use via_indexer_dal::{models::deposit::Deposit, Connection, Indexer, IndexerDal};
use zksync_types::l1::via_l1::ViaL1Deposit;

use crate::message_processors::MessageProcessor;

#[derive(Debug)]
pub struct L1ToL2MessageProcessor {
    client: Arc<BitcoinClient>,
}

impl L1ToL2MessageProcessor {
    pub fn new(client: Arc<BitcoinClient>) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl MessageProcessor for L1ToL2MessageProcessor {
    async fn process_messages(
        &mut self,
        storage: &mut Connection<'_, Indexer>,
        msgs: Vec<FullInscriptionMessage>,
        _: &mut BitcoinInscriptionIndexer,
    ) -> anyhow::Result<bool> {
        let mut deposits = Vec::new();

        for msg in msgs {
            if let FullInscriptionMessage::L1ToL2Message(l1_to_l2_msg) = msg {
                let tx_id = display_order(&l1_to_l2_msg.common.tx_id);

                if storage
                    .via_transactions_dal()
                    .deposit_exists(&tx_id)
                    .await?
                {
                    tracing::warn!(
                        "Deposit {} already indexed",
                        l1_to_l2_msg.common.tx_id.to_string()
                    );
                    continue;
                }

                let Some(l1_tx) = self.create_l1_tx_from_message(tx_id, &l1_to_l2_msg).await?
                else {
                    tracing::warn!("Invalid deposit, l1 tx_id {}", &l1_to_l2_msg.common.tx_id);
                    continue;
                };

                deposits.push(l1_tx);
            }
        }

        storage
            .via_transactions_dal()
            .insert_deposit_many(deposits)
            .await?;

        Ok(true)
    }
}

impl L1ToL2MessageProcessor {
    async fn create_l1_tx_from_message(
        &self,
        tx_id: Vec<u8>,
        msg: &L1ToL2Message,
    ) -> anyhow::Result<Option<Deposit>> {
        // jscpd:ignore-start Indexer decorates these protocol fields. Execution queues retain their transaction owner.
        let deposit = ViaL1Deposit {
            l2_receiver_address: msg.input.receiver_l2_address,
            amount: msg.amount.to_sat(),
            calldata: msg.input.call_data.clone(),
            l1_block_number: msg.common.block_height as u64,
            tx_index: msg
                .common
                .tx_index
                .ok_or_else(|| anyhow::anyhow!("deposit missing tx_index"))?,
            output_vout: msg
                .common
                .output_vout
                .ok_or_else(|| anyhow::anyhow!("deposit missing output_vout"))?,
        };

        // jscpd:ignore-end
        if let Some(l1_tx) = deposit.l1_tx() {
            tracing::info!(
                "Created L1 transaction with serial id {:?} (block {}) with deposit amount {} and tx hash {}",
                l1_tx.common_data.serial_id,
                l1_tx.common_data.eth_block,
                deposit.amount,
                l1_tx.common_data.canonical_tx_hash,
            );

            let height = u64::from(msg.common.block_height);
            // Missing transaction means reorg since scan. Error makes loop rescan chunk on next tick.
            let origin = deposit_origin(self.client.as_ref(), height, msg.common.tx_id)
                .await?
                .with_context(|| {
                    format!("deposit {} is no longer in block {height}", msg.common.tx_id)
                })?;

            return Ok(Some(Deposit {
                priority_id: deposit.priority_id().0 as i64,
                tx_id,
                bitcoin_txid: display_order(&origin.txid),
                sender: origin.sender,
                receiver: format!(
                    "0x{}",
                    deposit.l2_receiver_address.0.to_hex_string(Case::Lower)
                ),
                block_number: msg.common.block_height,
                value: deposit.amount as i64,
                calldata: deposit.calldata,
                canonical_tx_hash: l1_tx.common_data.canonical_tx_hash.0.into(),
                block_timestamp: origin.block_time,
            }));
        }
        Ok(None)
    }
}

/// Txid bytes in the order explorers show, as `deposits.tx_id` stores them.
fn display_order(txid: &Txid) -> Vec<u8> {
    txid.to_byte_array().into_iter().rev().collect()
}

/// A Deposit as its Bitcoin transaction shows it.
#[derive(Debug, PartialEq)]
struct DepositOrigin {
    txid: Txid,
    /// Address of the output that input 0 spends, empty for a coinbase or a script without an address.
    /// The bridge app funds every input from one payment address.
    sender: String,
    block_time: u64,
}

/// Reads the Deposit transaction from its block by the ntxid the parser records.
/// `None` when the block no longer holds it.
async fn deposit_origin(
    client: &dyn BitcoinOps,
    block_height: u64,
    ntxid: Txid,
) -> anyhow::Result<Option<DepositOrigin>> {
    let block = client.fetch_block(block_height.into()).await?;
    let Some(tx) = block.txdata.iter().find(|tx| Txid::from_raw_hash(tx.compute_ntxid()) == ntxid)
    else {
        return Ok(None);
    };
    let sender = if tx.is_coinbase() {
        String::new()
    } else {
        let spent = tx.input[0].previous_output;
        let parent = client.get_transaction(&spent.txid).await?;
        let output = parent
            .output
            .get(spent.vout as usize)
            .with_context(|| format!("transaction {} has no output {}", spent.txid, spent.vout))?;
        BitcoinAddress::from_script(&output.script_pubkey, client.get_network())
            .map_or_else(|_| String::new(), |address| address.to_string())
    };
    Ok(Some(DepositOrigin {
        txid: tx.compute_txid(),
        sender,
        block_time: block.header.time.into(),
    }))
}

/// Fills `sender` and `bitcoin_txid` of Deposits stored before the indexer recorded them.
/// A row whose transaction is no longer in its block stays as it is.
/// An error stops the repair: a rerun resumes it, since repaired rows no longer match.
pub(crate) async fn repair_deposits(
    client: &dyn BitcoinOps,
    storage: &mut Connection<'_, Indexer>,
) -> anyhow::Result<()> {
    let rows = storage.via_transactions_dal().deposits_without_bitcoin_txid().await?;
    let count = rows.len();
    for (block_number, tx_id) in rows {
        let mut ntxid: [u8; 32] = tx_id.as_slice().try_into()?;
        ntxid.reverse();
        let ntxid = Txid::from_byte_array(ntxid);
        let origin = deposit_origin(client, block_number as u64, ntxid)
            .await
            .with_context(|| format!("repairing deposit {ntxid}"))?;
        match origin {
            Some(origin) => {
                storage
                    .via_transactions_dal()
                    .set_deposit_origin(&tx_id, &origin.sender, &display_order(&origin.txid))
                    .await?
            }
            None => {
                tracing::warn!("Deposit {ntxid} is no longer in block {block_number}, not repaired")
            }
        }
    }
    if count > 0 {
        tracing::info!("Deposit repair checked {count} rows");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bitcoin::{
        absolute::LockTime, block, key::TweakedPublicKey, script::PushBytesBuf,
        transaction::Version, Address, Amount, Block, BlockHash, CompactTarget,
        CompressedPublicKey, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
        TxMerkleNode, TxOut, Witness,
    };
    use via_btc_client::inscriber::test_utils::MockBitcoinOps;

    use super::*;

    const BLOCK_TIME: u32 = 1_700_000_000;

    fn transaction(input: Vec<TxIn>, output: Vec<TxOut>) -> Transaction {
        Transaction { version: Version::TWO, lock_time: LockTime::ZERO, input, output }
    }

    fn spend(previous_output: OutPoint, script_sig: ScriptBuf) -> TxIn {
        TxIn { previous_output, script_sig, sequence: Sequence::MAX, witness: Witness::new() }
    }

    fn block(txdata: Vec<Transaction>) -> Block {
        Block {
            header: block::Header {
                version: block::Version::TWO,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: BLOCK_TIME,
                bits: CompactTarget::from_consensus(0),
                nonce: 0,
            },
            txdata,
        }
    }

    #[tokio::test]
    async fn sender_is_the_address_of_the_output_input_zero_spends() {
        let key: CompressedPublicKey =
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798".parse().unwrap();
        let nested = Address::p2shwpkh(&key, Network::Bitcoin);
        let owners = [
            nested.clone(),
            Address::p2wpkh(&key, Network::Bitcoin),
            Address::p2tr_tweaked(
                TweakedPublicKey::dangerous_assume_tweaked(key.0.x_only_public_key().0),
                Network::Bitcoin,
            ),
        ];
        let parent = transaction(
            vec![],
            owners
                .iter()
                .map(|owner| TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: owner.script_pubkey(),
                })
                .collect(),
        );

        for (vout, owner) in owners.iter().enumerate() {
            // Nested SegWit pushes its redeem script, which ntxid leaves out.
            let script_sig = if owner == &nested {
                let redeem =
                    PushBytesBuf::try_from(ScriptBuf::new_p2wpkh(&key.wpubkey_hash()).into_bytes())
                        .unwrap();
                ScriptBuf::builder().push_slice(redeem).into_script()
            } else {
                ScriptBuf::new()
            };
            let deposit = transaction(
                vec![spend(OutPoint::new(parent.compute_txid(), vout as u32), script_sig)],
                vec![],
            );
            let client = MockBitcoinOps {
                transaction: Some(parent.clone()),
                block: Some(block(vec![deposit.clone()])),
                ..Default::default()
            };

            let origin = deposit_origin(&client, 1, Txid::from_raw_hash(deposit.compute_ntxid()))
                .await
                .unwrap()
                .unwrap();

            assert_eq!(
                origin,
                DepositOrigin {
                    txid: deposit.compute_txid(),
                    sender: owner.to_string(),
                    block_time: BLOCK_TIME.into(),
                }
            );
            assert_eq!(
                display_order(&origin.txid).to_hex_string(Case::Lower),
                deposit.compute_txid().to_string()
            );
            if owner == &nested {
                assert_ne!(origin.txid, Txid::from_raw_hash(deposit.compute_ntxid()));
            }
        }
    }

    #[tokio::test]
    async fn coinbase_has_no_sender_and_a_transaction_not_in_the_block_has_no_origin() {
        let coinbase =
            transaction(vec![spend(OutPoint::null(), ScriptBuf::from_bytes(vec![0x51]))], vec![]);
        let client =
            MockBitcoinOps { block: Some(block(vec![coinbase.clone()])), ..Default::default() };

        let origin = deposit_origin(&client, 1, Txid::from_raw_hash(coinbase.compute_ntxid()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(origin.sender, "");
        assert_eq!(deposit_origin(&client, 1, Txid::all_zeros()).await.unwrap(), None);
    }
}
