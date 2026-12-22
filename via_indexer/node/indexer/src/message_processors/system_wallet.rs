use std::sync::Arc;

use via_btc_client::{
    client::BitcoinClient,
    indexer::MessageParser,
    traits::BitcoinOps,
    types::{BitcoinAddress, CommonFields, FullInscriptionMessage, NetworkUnchecked, UpdateBridge},
};
use via_indexer_dal::{Connection, Indexer, IndexerDal};
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails, WalletInfo, WalletRole};

#[derive(Debug)]
pub struct SystemWalletProcessor {
    btc_client: Arc<BitcoinClient>,
}

impl SystemWalletProcessor {
    pub fn new(btc_client: Arc<BitcoinClient>) -> Self {
        Self { btc_client }
    }

    /// Compare updates in order without changing the wallets that authorize the block.
    /// Only a block with a wallet message needs a private copy.
    pub async fn process_block(
        &self,
        storage: &mut Connection<'_, Indexer>,
        msgs: &[FullInscriptionMessage],
        wallets: &mut Arc<SystemWallets>,
    ) -> anyhow::Result<bool> {
        let mut wallets_updated = false;
        for msg in msgs {
            let rotation = match msg {
                FullInscriptionMessage::UpdateGovernance(m) => rotate_address(
                    &m.common,
                    WalletRole::Gov,
                    &mut Arc::make_mut(wallets).governance,
                    &m.input.address,
                ),
                FullInscriptionMessage::UpdateSequencer(m) => rotate_address(
                    &m.common,
                    WalletRole::Sequencer,
                    &mut Arc::make_mut(wallets).sequencer,
                    &m.input.address,
                ),
                FullInscriptionMessage::UpdateBridge(m) => {
                    self.rotate_bridge(m, Arc::make_mut(wallets)).await
                }
                _ => None,
            };
            let Some((common, roles)) = rotation else {
                continue;
            };
            // Separate approvals can reuse a proposal, so each row identifies its approval.
            let details = SystemWalletsDetails(
                roles
                    .into_iter()
                    .map(|(role, addresses)| (role, WalletInfo { addresses, txid: common.tx_id }))
                    .collect(),
            );
            storage.via_wallet_dal().insert_wallets(&details, common.block_height.into()).await?;
            tracing::debug!("Staged wallet update at block {}", common.block_height);
            wallets_updated = true;
        }
        Ok(wallets_updated)
    }

    async fn rotate_bridge<'a>(
        &self,
        update: &'a UpdateBridge,
        wallets: &mut SystemWallets,
    ) -> Option<Rotation<'a>> {
        let proposal_tx_id = update.input.proposal_tx_id;
        let proposal_tx = self
            .btc_client
            .get_transaction(&proposal_tx_id)
            .await
            .inspect_err(|err| {
                tracing::warn!("Failed to fetch bridge proposal {proposal_tx_id}: {err}")
            })
            .ok()?;

        let network = self.btc_client.get_network();
        let Some(FullInscriptionMessage::UpdateBridgeProposal(proposal)) =
            MessageParser::new(network)
                .parse_system_transaction(&proposal_tx, update.common.block_height, None)
                .into_iter()
                .next()
        else {
            return None;
        };

        let bridge = match proposal.input.bridge_musig2_address.require_network(network) {
            Ok(address) => address,
            Err(err) => {
                tracing::error!("Failed to parse bridge address: {}", err);
                return None;
            }
        };
        if wallets.bridge == bridge {
            tracing::info!("Bridge wallet already exists, skipping");
            return None;
        }

        let verifiers = proposal
            .input
            .verifier_p2wpkh_addresses
            .into_iter()
            .map(|address| address.assume_checked())
            .collect();
        wallets.bridge.clone_from(&bridge);
        wallets.verifiers.clone_from(&verifiers);
        Some((
            &update.common,
            vec![(WalletRole::Bridge, vec![bridge]), (WalletRole::Verifier, verifiers)],
        ))
    }
}

type Rotation<'a> = (&'a CommonFields, Vec<(WalletRole, Vec<BitcoinAddress>)>);

fn rotate_address<'a>(
    common: &'a CommonFields,
    role: WalletRole,
    current: &mut BitcoinAddress,
    address: &BitcoinAddress<NetworkUnchecked>,
) -> Option<Rotation<'a>> {
    let address = address.assume_checked_ref();
    if current == address {
        return None;
    }
    current.clone_from(address);
    Some((common, vec![(role, vec![address.clone()])]))
}
