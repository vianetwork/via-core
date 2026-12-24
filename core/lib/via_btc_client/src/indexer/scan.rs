use anyhow::{ensure, Context};
use zksync_types::{
    btc_block::{BitcoinBlock, ScanCheckpoint},
    via_wallet::{SystemWalletsDetails, WalletRole},
};

use super::BitcoinInscriptionIndexer;
use crate::{
    client::{ActiveCheckpoint, BitcoinClient},
    types::FullInscriptionMessage,
};

#[derive(Debug)]
pub struct ScannedBlocks {
    pub checkpoint: ScanCheckpoint,
    pub verified: Vec<BitcoinBlock>,
    pub messages: Vec<FullInscriptionMessage>,
    pub wallets: SystemWalletsDetails,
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

    /// The opening wallets authorize the entire block. A new role can authorize only the next one.
    pub async fn scan(
        &mut self,
        mut start: ActiveCheckpoint,
        end: u32,
    ) -> anyhow::Result<ScannedBlocks> {
        let mut last = start.block;
        ensure!(last.height < end && end <= start.tip, "Invalid Bitcoin scan range");
        let mut messages = Vec::new();
        let mut times = Vec::new();
        let mut wallets = SystemWalletsDetails::default();
        while last.height < end {
            let (block, body) = self.client.next_block(&mut start, last, end).await?;
            let height = block.height;
            let first = messages.len();
            self.parse_block(height, &body, &mut messages)
                .await
                .with_context(|| format!("Failed to scan Bitcoin block {height}"))?;
            let boundary = messages[first..].iter().any(|message| {
                matches!(
                    message,
                    FullInscriptionMessage::UpdateGovernance(_)
                        | FullInscriptionMessage::UpdateSequencer(_)
                        | FullInscriptionMessage::UpdateBridge(_)
                )
            });
            last = block;
            times.push(body.header.time);
            if boundary {
                wallets = self.wallet_changes(&messages[first..], &mut start.branch, &body).await?;
                break;
            }
        }
        messages.shrink_to_fit();
        let checkpoint = self.client.bind_inclusions(&mut start.branch, last).await?;
        Ok(ScannedBlocks { checkpoint, verified: start.branch.verified, messages, wallets, times })
    }
}
