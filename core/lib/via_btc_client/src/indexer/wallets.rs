use std::collections::HashSet;

use anyhow::Context;
use bitcoin::{address::NetworkUnchecked, Address, Txid};
use zksync_types::via_wallet::{SystemWalletsDetails, WalletInfo, WalletRole};

use super::BitcoinInscriptionIndexer;
use crate::{
    client::Branch,
    traits::BitcoinOps,
    types::{FullInscriptionMessage, UpdateBridge},
};

/// Only valid instructions compete. An identical second approval also conflicts.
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
    fn wallet_address(&self, role: WalletRole, raw: Address<NetworkUnchecked>) -> Option<Address> {
        raw.require_network(self.client.get_network()).ok().filter(|address| role.accepts(address))
    }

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
                    if let Some(address) =
                        self.wallet_address(WalletRole::Gov, m.input.address.clone())
                    {
                        governance.add(WalletRole::Gov, height, (m.common.tx_id, address));
                    }
                }
                FullInscriptionMessage::UpdateSequencer(m) => {
                    if let Some(address) =
                        self.wallet_address(WalletRole::Sequencer, m.input.address.clone())
                    {
                        sequencer.add(WalletRole::Sequencer, height, (m.common.tx_id, address));
                    }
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
                if current != &address {
                    changes.0.insert(role, single(txid, address));
                }
            }
        }
        if let Candidates::One((txid, address, verifiers)) = bridge {
            if address != self.wallets.bridge {
                changes.0.insert(WalletRole::Bridge, single(txid, address));
                changes.0.insert(WalletRole::Verifier, WalletInfo { addresses: verifiers, txid });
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
    ) -> anyhow::Result<Option<(Address, Vec<Address>)>> {
        let txid = approval.input.proposal_tx_id;
        let height = approval.common.block_height;
        let messages = self
            .approved_messages(branch, body, &approval.common, txid)
            .await
            .context("Cannot verify bridge proposal")?;
        let Some(FullInscriptionMessage::UpdateBridgeProposal(proposal)) =
            messages.into_iter().next()
        else {
            return Ok(None);
        };
        let input = proposal.input;
        let Some(address) = self.wallet_address(WalletRole::Bridge, input.bridge_musig2_address)
        else {
            tracing::warn!(%txid, height, "Invalid bridge address");
            return Ok(None);
        };
        let members = input
            .verifier_p2wpkh_addresses
            .into_iter()
            .map(|raw| self.wallet_address(WalletRole::Verifier, raw))
            .collect::<Option<Vec<_>>>();
        let Some(members) = members.filter(|members| {
            let mut seen = HashSet::new();
            !members.is_empty() && members.iter().all(|member| seen.insert(member))
        }) else {
            tracing::warn!(%txid, height, "Invalid bridge verifier set");
            return Ok(None);
        };
        Ok(Some((address, members)))
    }
}

fn single(txid: Txid, address: Address) -> WalletInfo {
    WalletInfo { txid, addresses: vec![address] }
}
