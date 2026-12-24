use anyhow::Context;
use bitcoin::{Address, Txid};
use zksync_types::via_wallet::{SystemWalletsDetails, WalletInfo, WalletRole};

use super::BitcoinInscriptionIndexer;
use crate::{client::Branch, traits::BitcoinOps, types::FullInscriptionMessage};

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
    pub(super) async fn wallet_changes(
        &self,
        messages: &[FullInscriptionMessage],
        branch: &mut Branch,
        body: &bitcoin::Block,
    ) -> anyhow::Result<SystemWalletsDetails> {
        let mut governance = Candidates::default();
        let mut sequencer = Candidates::default();
        let mut bridge = Candidates::default();
        for message in messages {
            match message {
                FullInscriptionMessage::UpdateGovernance(m) => {
                    governance.add(
                        WalletRole::Gov,
                        m.common.block_height,
                        (m.common.tx_id, m.input.address.assume_checked_ref()),
                    );
                }
                FullInscriptionMessage::UpdateSequencer(m) => {
                    sequencer.add(
                        WalletRole::Sequencer,
                        m.common.block_height,
                        (m.common.tx_id, m.input.address.assume_checked_ref()),
                    );
                }
                FullInscriptionMessage::UpdateBridge(approval) => {
                    let txid = approval.input.proposal_tx_id;
                    let height = approval.common.block_height;
                    let (block, message) = self.client.mined_message(branch, txid, Some(body)).await.with_context(|| {
                        format!(
                            "Cannot verify bridge proposal {txid} at Bitcoin block {height} (normalized approval ID {})",
                            approval.common.tx_id
                        )
                    })?;
                    if block.height > height {
                        tracing::warn!(%txid, height, proposal_height = block.height, "Late bridge proposal");
                        continue;
                    }
                    let Some(FullInscriptionMessage::UpdateBridgeProposal(proposal)) = message
                    else {
                        tracing::warn!(%txid, height, "Approved transaction contains no bridge proposal");
                        continue;
                    };
                    let input = proposal.input;
                    let network = self.client.get_network();
                    let Ok(address) = input.bridge_musig2_address.require_network(network) else {
                        tracing::warn!("Ignoring bridge proposal for another network");
                        continue;
                    };
                    // The same proposal may be approved again after switching away.
                    bridge.add(
                        WalletRole::Bridge,
                        height,
                        (approval.common.tx_id, address, input.verifier_p2wpkh_addresses),
                    );
                }
                _ => {}
            }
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
        Ok(changes)
    }
}

fn single(txid: Txid, address: Address) -> WalletInfo {
    WalletInfo { txid, addresses: vec![address] }
}
