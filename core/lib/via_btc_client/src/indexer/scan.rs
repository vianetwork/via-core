use anyhow::{ensure, Context};
use zksync_types::{
    btc_block::{BitcoinBlock, ScanCheckpoint},
    via_wallet::{SystemWalletsDetails, WalletRole},
};

use super::BitcoinInscriptionIndexer;
use crate::{
    client::{ActiveCheckpoint, BitcoinClient, Branch},
    types::{CommonFields, FullInscriptionMessage, SystemContractUpgradeProposalInput},
};

/// Only the main node and verifier select protocol versions from Bitcoin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeScanMode {
    Required,
    Ignore,
}

#[derive(Debug)]
pub struct ScannedBlocks {
    pub checkpoint: ScanCheckpoint,
    pub verified: Vec<BitcoinBlock>,
    pub messages: Vec<FullInscriptionMessage>,
    pub wallets: SystemWalletsDetails,
    pub upgrades: Vec<SystemContractUpgradeProposalInput>,
    times: Vec<u32>,
}

impl ScannedBlocks {
    pub fn changed_wallets(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.wallets.0.iter().filter_map(|(role, wallet)| {
            if *role == WalletRole::Verifier {
                return None;
            }
            Some((role.to_string(), wallet.addresses.first()?.to_string()))
        })
    }

    /// Payment times come from the same block bodies as the transactions.
    pub fn block_time(&self, height: u32) -> anyhow::Result<u64> {
        let offset = self.checkpoint.block.height.checked_sub(height).context("Future payment")?;
        self.times
            .iter()
            .rev()
            .nth(offset as usize)
            .copied()
            .map(u64::from)
            .context("Payment before scan")
    }
}

impl BitcoinInscriptionIndexer {
    pub fn client(&self) -> &std::sync::Arc<BitcoinClient> {
        &self.client
    }

    // Record late inclusions too. A fork that removes one invalidates the decision to skip it.
    pub(super) async fn approved_messages(
        &self,
        branch: &mut Branch,
        body: &bitcoin::Block,
        approval: &CommonFields,
        txid: bitcoin::Txid,
    ) -> anyhow::Result<Vec<FullInscriptionMessage>> {
        let height = approval.block_height;
        let (block, messages) =
            self.client.mined_messages(branch, txid, Some(body)).await.with_context(|| {
                format!(
                    "Proposal {txid} at Bitcoin block {height} (normalized approval ID {})",
                    approval.tx_id
                )
            })?;
        if block.height > height {
            tracing::warn!(%txid, height, proposal_height = block.height, "Late governance proposal");
            return Ok(Vec::new());
        }
        Ok(messages)
    }

    /// The opening wallets authorize the entire block. A new role can authorize only the next one.
    pub async fn scan(
        &mut self,
        mut start: ActiveCheckpoint,
        end: u32,
        mode: UpgradeScanMode,
    ) -> anyhow::Result<ScannedBlocks> {
        let mut last = start.block;
        ensure!(last.height < end && end <= start.tip, "Invalid Bitcoin scan range");
        let mut messages = Vec::new();
        let mut times = Vec::new();
        let mut upgrades = Vec::new();
        let mut wallets = SystemWalletsDetails::default();
        while last.height < end {
            let (block, body) = self.client.next_block(&mut start, last, end).await?;
            let height = block.height;
            let first = messages.len();
            self.parse_block(height, &body, &mut messages)
                .await
                .with_context(|| format!("Failed to scan Bitcoin block {height}"))?;
            if mode == UpgradeScanMode::Required {
                for message in &messages[first..] {
                    let FullInscriptionMessage::SystemContractUpgrade(approval) = message else {
                        continue;
                    };
                    let proposals = self
                        .approved_messages(
                            &mut start.branch,
                            &body,
                            &approval.common,
                            approval.input.proposal_tx_id,
                        )
                        .await
                        .context("Cannot verify protocol upgrade proposal")?;
                    for proposal in proposals {
                        if let FullInscriptionMessage::SystemContractUpgradeProposal(proposal) =
                            proposal
                        {
                            upgrades.push(proposal.input);
                        }
                    }
                }
            }
            last = block;
            times.push(body.header.time);
            if let Some(changes) =
                self.wallet_changes(height, &messages[first..], &mut start.branch, &body).await?
            {
                wallets = changes;
                break;
            }
        }
        messages.shrink_to_fit();
        let checkpoint = self.client.bind_inclusions(&mut start.branch, last).await?;
        Ok(ScannedBlocks {
            checkpoint,
            verified: start.branch.verified,
            messages,
            wallets,
            upgrades,
            times,
        })
    }
}
