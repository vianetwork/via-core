use std::sync::Arc;

use via_btc_client::{
    client::BitcoinClient,
    traits::BitcoinOps,
    types::{BitcoinSecp256k1::hashes::Hash, FullInscriptionMessage},
};
use via_indexer_dal::{models::withdraw::Withdrawal, Connection, Indexer, IndexerDal};

use crate::message_processors::MessageProcessor;

#[derive(Debug)]
pub struct WithdrawalProcessor {
    client: Arc<BitcoinClient>,
}

impl WithdrawalProcessor {
    pub fn new(client: Arc<BitcoinClient>) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl MessageProcessor for WithdrawalProcessor {
    async fn process_messages(
        &self,
        storage: &mut Connection<'_, Indexer>,
        msgs: &[FullInscriptionMessage],
    ) -> anyhow::Result<()> {
        for msg in msgs {
            if let FullInscriptionMessage::BridgeWithdrawal(withdrawal_msg) = msg {
                let tx_id = withdrawal_msg.common.tx_id;
                let withdrawals = &withdrawal_msg.input.withdrawals;

                let block = self
                    .client
                    .get_block_stats(withdrawal_msg.common.block_height as u64)
                    .await?;

                for w in withdrawals {
                    storage
                        .via_transactions_dal()
                        .insert_withdraw(Withdrawal {
                            id: w.l2_meta.l2_id.clone(),
                            tx_id: tx_id.as_byte_array().to_vec(),
                            vout: w.vout,
                            l2_tx_log_index: i64::from(w.l2_meta.l2_tx_event_index),
                            block_number: i64::from(withdrawal_msg.common.block_height),
                            receiver: w.receiver.to_string(),
                            value: i64::try_from(w.value.to_sat())?,
                            timestamp: block.time as i64,
                        })
                        .await?;
                }

                tracing::debug!(%tx_id, outputs = withdrawals.len(), "Staged bridge withdrawal");
            }
        }

        Ok(())
    }
}
