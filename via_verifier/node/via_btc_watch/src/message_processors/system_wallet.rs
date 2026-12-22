use std::sync::Arc;

use via_btc_client::{
    client::BitcoinClient,
    indexer::BitcoinInscriptionIndexer,
    traits::BitcoinOps,
    types::{
        BitcoinAddress, FullInscriptionMessage, UpdateBridgeProposal, UpdateGovernance,
        UpdateSequencer,
    },
};
use via_verifier_dal::{Connection, Verifier, VerifierDal};
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails, WalletInfo, WalletRole};

use crate::{
    message_processors::{MessageProcessor, MessageProcessorError},
    metrics::METRICS,
};

// jscpd:ignore-start Each node constructs its wallet processor against node-local SQL owner and lifecycle.
#[derive(Debug)]
pub struct SystemWalletProcessor {
    /// BTC client
    btc_client: Arc<BitcoinClient>,
}

impl SystemWalletProcessor {
    pub fn new(btc_client: Arc<BitcoinClient>) -> Self {
        Self { btc_client }
    }
}
// jscpd:ignore-end

#[async_trait::async_trait]
impl MessageProcessor for SystemWalletProcessor {
    async fn process_messages(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
        msgs: Vec<FullInscriptionMessage>,
        _: &mut BitcoinInscriptionIndexer,
    ) -> Result<Option<u32>, MessageProcessorError> {
        // jscpd:ignore-start Each node dispatches wallet changes to its own wallet DAL and metrics.
        let mut changed_at = None;
        for msg in FullInscriptionMessage::sort_messages(msgs) {
            let applied = match msg {
                FullInscriptionMessage::UpdateGovernance(m) => self.handle_update_governance(storage, m).await?,
                FullInscriptionMessage::UpdateSequencer(m) => self.handle_update_sequencer(storage, m).await?,
                FullInscriptionMessage::UpdateBridge(approval) => {
                    let Some(proposal) = self.btc_client.bridge_proposal(&approval).await? else {
                        continue;
                    };
                    self.handle_update_bridge_proposal(storage, approval.common.block_height, proposal).await?
                }
                _ => continue,
            };
            changed_at = changed_at.or(applied);
        }
        Ok(changed_at)
        // jscpd:ignore-end
    }
}

impl SystemWalletProcessor {
    async fn handle_update_bridge_proposal(
        &self,
        storage: &mut Connection<'_, Verifier>,
        height: u32,
        proposal: UpdateBridgeProposal,
    ) -> Result<Option<u32>, MessageProcessorError> {
        let wallets = storage.via_wallet_dal().get_system_wallets_raw(height.into()).await?;
        // jscpd:ignore-start The verifier writes its own wallet rows and reports them through via_verifier_btc_watch metrics.
        let system_wallets = SystemWallets::try_from(wallets.unwrap_or_default())?;
        let new_bridge_address = match proposal
            .input
            .bridge_musig2_address
            .require_network(self.btc_client.get_network())
        {
            Ok(address) => address,
            Err(err) => {
                tracing::error!("Failed to parse bridge address: {}", err);
                return Ok(None);
            }
        };
        if system_wallets.bridge == new_bridge_address {
            tracing::info!("Bridge wallet already exists, skipping");
            return Ok(None);
        }

        let txid = proposal.common.tx_id;
        let mut wallets_details = SystemWalletsDetails::default();
        wallets_details.0.insert(
            WalletRole::Bridge,
            WalletInfo { addresses: vec![new_bridge_address.clone()], txid },
        );
        let addresses = proposal
            .input
            .verifier_p2wpkh_addresses
            .into_iter()
            .map(|address| address.assume_checked())
            .collect::<Vec<BitcoinAddress>>();
        wallets_details.0.insert(WalletRole::Verifier, WalletInfo { addresses, txid });
        storage.via_wallet_dal().insert_wallets(&wallets_details, height.into()).await?;
        METRICS.system_wallets[&(WalletRole::Bridge.to_string(), new_bridge_address.to_string())]
            .inc();
        tracing::info!(height, proposal_height = proposal.common.block_height, bridge = %new_bridge_address, "Staged bridge wallet change");
        // jscpd:ignore-end
        Ok(Some(height))
    }

    async fn handle_update_sequencer(
        &self, storage: &mut Connection<'_, Verifier>, update_sequencer_msg: UpdateSequencer,
    ) -> Result<Option<u32>, MessageProcessorError> {
        tracing::info!("Received UpdateSequencer message");

        let system_wallets_map = storage
            .via_wallet_dal()
            .get_system_wallets_raw(update_sequencer_msg.common.block_height as i64)
            .await
            .unwrap()
            .unwrap_or_default();

        let system_wallets = SystemWallets::try_from(system_wallets_map)?;

        let new_sequencer_address = update_sequencer_msg.input.address.assume_checked();

        // Skip if sequencer already registered
        if system_wallets.sequencer == new_sequencer_address {
            tracing::info!("Sequencer wallet already exists, skipping");
            return Ok(None);
        }

        let mut wallets_details = SystemWalletsDetails::default();

        wallets_details.0.insert(
            WalletRole::Sequencer,
            WalletInfo { addresses: vec![new_sequencer_address.clone()], txid: update_sequencer_msg.common.tx_id },
        );

        storage
            .via_wallet_dal()
            .insert_wallets(&wallets_details, update_sequencer_msg.common.block_height as i64)
            .await?;

        tracing::info!("New sequencer address updated: {:?}", &wallets_details);

        METRICS.system_wallets[&(WalletRole::Sequencer.to_string(), new_sequencer_address.to_string())].inc();

        Ok(Some(update_sequencer_msg.common.block_height))
    }

    async fn handle_update_governance(
        &self, storage: &mut Connection<'_, Verifier>, update_governance_msg: UpdateGovernance,
    ) -> Result<Option<u32>, MessageProcessorError> {
        tracing::info!("Received UpdateGovernance message");

        let system_wallets_map = storage
            .via_wallet_dal()
            .get_system_wallets_raw(update_governance_msg.common.block_height as i64)
            .await
            .unwrap()
            .unwrap_or_default();

        let system_wallets = SystemWallets::try_from(system_wallets_map)?;

        let new_governance_address = update_governance_msg.input.address.assume_checked();

        // Skip if sequencer already registered
        if system_wallets.governance == new_governance_address {
            tracing::info!("Sequencer wallet already exists, skipping");
            return Ok(None);
        }

        let mut wallets_details = SystemWalletsDetails::default();

        wallets_details.0.insert(
            WalletRole::Gov,
            WalletInfo { addresses: vec![new_governance_address.clone()], txid: update_governance_msg.common.tx_id },
        );

        storage
            .via_wallet_dal()
            .insert_wallets(&wallets_details, update_governance_msg.common.block_height as i64)
            .await?;

        tracing::info!("New governance address updated: {:?}", &wallets_details);

        METRICS.system_wallets[&(WalletRole::Gov.to_string(), new_governance_address.to_string())].inc();

        Ok(Some(update_governance_msg.common.block_height))
    }
}
