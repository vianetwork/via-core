use anyhow::Context;
use bitcoin::{address::NetworkUnchecked, Address, Txid};
use zksync_types::via_wallet::{SystemWalletsDetails, WalletInfo, WalletRole};

use super::BitcoinInscriptionIndexer;
use crate::{
    client::Branch,
    traits::BitcoinOps,
    types::{FullInscriptionMessage, UpdateBridge},
};

/// Count instructions before comparing addresses. An identical second approval also conflicts.
#[derive(Default)]
enum Candidates<T> {
    #[default]
    None,
    One(T),
    Conflict,
}

impl<T> Candidates<T> {
    fn add(&mut self, role: WalletRole, height: u32, value: T) {
        *self = match self {
            Self::None => Self::One(value),
            Self::One(_) => {
                tracing::warn!(%role, height, "Ignoring competing wallet changes");
                Self::Conflict
            }
            Self::Conflict => return,
        };
    }
}

impl BitcoinInscriptionIndexer {
    /// Only the final block of a scan may contain wallet instructions.
    /// `None` lets the scan continue.
    /// Any instruction ends it, even one that changes no wallet.
    pub(super) async fn wallet_changes(
        &self,
        height: u32,
        messages: &[FullInscriptionMessage],
        branch: &mut Branch,
        body: &bitcoin::Block,
    ) -> anyhow::Result<Option<SystemWalletsDetails>> {
        let mut found = false;
        let mut governance = Candidates::default();
        let mut sequencer = Candidates::default();
        let mut bridge = Candidates::default();
        for message in messages {
            match message {
                FullInscriptionMessage::UpdateGovernance(m) => {
                    let address = m.input.address.assume_checked_ref();
                    governance.add(WalletRole::Gov, height, (m.common.tx_id, address));
                }
                FullInscriptionMessage::UpdateSequencer(m) => {
                    let address = m.input.address.assume_checked_ref();
                    sequencer.add(WalletRole::Sequencer, height, (m.common.tx_id, address));
                }
                FullInscriptionMessage::UpdateBridge(m) => {
                    // A proposal can be approved again after switching away. Keep the approval ID.
                    let approved = self.approved_bridge(m, branch, body).await?;
                    if let Some((address, verifiers)) = approved {
                        let change = (m.common.tx_id, address, verifiers);
                        bridge.add(WalletRole::Bridge, height, change);
                    }
                }
                _ => continue,
            }
            found = true;
        }
        if !found {
            return Ok(None);
        }

        let mut changes = SystemWalletsDetails::default();
        for (role, current, candidates) in [
            (WalletRole::Gov, &self.wallets.governance, governance),
            (WalletRole::Sequencer, &self.wallets.sequencer, sequencer),
        ] {
            if let Candidates::One((txid, address)) = candidates {
                if current != address {
                    changes.0.insert(role, single(txid, address.clone()));
                }
            }
        }
        if let Candidates::One((txid, address, verifiers)) = bridge {
            if address != self.wallets.bridge {
                let addresses = verifiers.into_iter().map(Address::assume_checked).collect();
                changes.0.insert(WalletRole::Bridge, single(txid, address));
                changes.0.insert(WalletRole::Verifier, WalletInfo { addresses, txid });
            }
        }
        Ok(Some(changes))
    }

    /// Only a timely proposal for this network counts as a bridge instruction.
    async fn approved_bridge(
        &self,
        approval: &UpdateBridge,
        branch: &mut Branch,
        body: &bitcoin::Block,
    ) -> anyhow::Result<Option<(Address, Vec<Address<NetworkUnchecked>>)>> {
        let txid = approval.input.proposal_tx_id;
        let height = approval.common.block_height;
        let (block, message) =
            self.client.mined_message(branch, txid, Some(body)).await.with_context(|| {
                format!(
                    "Cannot verify bridge proposal {txid} at Bitcoin block {height} (normalized approval ID {})",
                    approval.common.tx_id
                )
            })?;
        if block.height > height {
            tracing::warn!(%txid, height, proposal_height = block.height, "Late bridge proposal");
            return Ok(None);
        }
        let Some(FullInscriptionMessage::UpdateBridgeProposal(proposal)) = message else {
            tracing::warn!(%txid, height, "Approved transaction contains no bridge proposal");
            return Ok(None);
        };
        let input = proposal.input;
        let network = self.client.get_network();
        let Ok(address) = input.bridge_musig2_address.require_network(network) else {
            tracing::warn!("Ignoring bridge proposal for another network");
            return Ok(None);
        };
        Ok(Some((address, input.verifier_p2wpkh_addresses)))
    }
}

fn single(txid: Txid, address: Address) -> WalletInfo {
    WalletInfo { txid, addresses: vec![address] }
}
