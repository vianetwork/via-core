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
}

impl SystemWalletProcessor {
    /// Records one block's rotations and applies each to `wallets`, so a later one compares against it.
    pub async fn process_block(
        &self,
        storage: &mut Connection<'_, Indexer>,
        msgs: &[FullInscriptionMessage],
        wallets: &mut SystemWallets,
    ) -> anyhow::Result<bool> {
        let mut wallets_updated = false;
        for msg in msgs {
            let rotation = match msg {
                FullInscriptionMessage::UpdateGovernance(m) => {
                    role_rotation(&m.common, WalletRole::Gov, &wallets.governance, &m.input.address)
                }
                FullInscriptionMessage::UpdateSequencer(m) => {
                    role_rotation(&m.common, WalletRole::Sequencer, &wallets.sequencer, &m.input.address)
                }
                FullInscriptionMessage::UpdateBridge(m) => self.bridge_rotation(m, wallets).await,
                _ => None,
            };
            let Some((common, roles)) = rotation else {
                continue;
            };
            for (role, addresses) in &roles {
                match role {
                    WalletRole::Sequencer => wallets.sequencer = addresses[0].clone(),
                    WalletRole::Gov => wallets.governance = addresses[0].clone(),
                    WalletRole::Bridge => wallets.bridge = addresses[0].clone(),
                    WalletRole::Verifier => wallets.verifiers = addresses.clone(),
                }
            }
            // Rows carry authorizing update's ID: reused proposal rotates again.
            let details = SystemWalletsDetails(
                roles
                    .into_iter()
                    .map(|(role, addresses)| (role, WalletInfo { addresses, txid: common.tx_id }))
                    .collect(),
            );
            storage
                .via_wallet_dal()
                .insert_wallets(&details, common.block_height.into())
                .await?;
            tracing::info!("System wallets rotated: {details:?}");
            wallets_updated = true;
        }
        Ok(wallets_updated)
    }

    async fn bridge_rotation<'a>(
        &self,
        update: &'a UpdateBridge,
        wallets: &SystemWallets,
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
        Some((
            &update.common,
            vec![(WalletRole::Bridge, vec![bridge]), (WalletRole::Verifier, verifiers)],
        ))
    }
}

type Rotation<'a> = (&'a CommonFields, Vec<(WalletRole, Vec<BitcoinAddress>)>);

fn role_rotation<'a>(
    common: &'a CommonFields,
    role: WalletRole,
    current: &BitcoinAddress,
    address: &BitcoinAddress<NetworkUnchecked>,
) -> Option<Rotation<'a>> {
    let address = address.assume_checked_ref();
    (current != address).then(|| (common, vec![(role, vec![address.clone()])]))
}
