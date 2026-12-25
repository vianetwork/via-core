use anyhow::{ensure, Context};
use bitcoin::{BlockHash, Txid};
use zksync_basic_types::L1BatchNumber;

/// A height alone can name different Bitcoin blocks after a reorganization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitcoinBlock {
    pub height: u32,
    pub hash: BlockHash,
}

#[derive(Debug, thiserror::Error)]
#[error("Bitcoin reader stopped. Saved block {} ({}) was replaced. Preserve history and reconcile.", .0.height, .0.hash)]
pub struct ReplacedBlock(pub BitcoinBlock);

impl BitcoinBlock {
    pub fn replaced(self) -> anyhow::Error {
        ReplacedBlock(self).into()
    }

    pub fn check_detector(self, recorded: Option<String>) -> anyhow::Result<()> {
        ensure!(
            recorded.is_some_and(|hash| hash.parse::<BlockHash>().ok() == Some(self.hash)),
            "Bitcoin detector and reader disagree at block {} ({}). Retry after header synchronization.",
            self.height,
            self.hash
        );
        Ok(())
    }
}

/// A late proposal can justify advancing past its approval before the reader reaches the proposal.
/// The furthest such inclusion must descend from the checkpoint and every earlier dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanCheckpoint {
    pub block: BitcoinBlock,
    pub required: Option<BitcoinBlock>,
}

impl ScanCheckpoint {
    pub fn at(height: u32, hash: BlockHash) -> Self {
        Self {
            block: BitcoinBlock { height, hash },
            required: None,
        }
    }

    pub fn through(self) -> BitcoinBlock {
        self.required.unwrap_or(self.block)
    }

    /// An active checkpoint can still lack an eligible wallet rotation.
    pub fn is_caught_up(self, tip: u64, confirmations: u64) -> bool {
        tip.checked_sub(confirmations) == Some(u64::from(self.block.height))
    }

    /// The detector can see a saved dependency before it has a local header for it.
    pub fn displaced_in(self, headers: &[(i64, BlockHash)]) -> Option<BitcoinBlock> {
        [Some(self.block), self.required]
            .into_iter()
            .flatten()
            .find(|saved| {
                headers
                    .iter()
                    .any(|&(height, hash)| height == i64::from(saved.height) && hash != saved.hash)
            })
    }

    pub fn into_storage(self) -> (i64, String, Option<i64>, Option<String>) {
        let (height, hash) = self
            .required
            .map(|b| (i64::from(b.height), b.hash.to_string()))
            .unzip();
        (
            self.block.height.into(),
            self.block.hash.to_string(),
            height,
            hash,
        )
    }

    pub fn from_storage(
        height: i64,
        hash: Option<String>,
        required_height: Option<i64>,
        required_hash: Option<String>,
    ) -> anyhow::Result<Self> {
        let height = u32::try_from(height)
            .with_context(|| format!("Invalid history checkpoint {height}"))?;
        ensure!(
            height > 0,
            "Missing or zero history checkpoint. History preserved."
        );
        let hash =
            hash.context("Bitcoin checkpoint has no block hash. Reconcile before resuming.")?;
        let mut checkpoint = Self::at(
            height,
            hash.parse().context("Invalid Bitcoin checkpoint hash")?,
        );
        match (required_height, required_hash) {
            (None, None) => {}
            (Some(later), Some(hash)) if later > i64::from(height) => {
                checkpoint.required = Some(BitcoinBlock {
                    height: u32::try_from(later)?,
                    hash: hash.parse().context("Invalid Bitcoin dependency hash")?,
                });
            }
            _ => anyhow::bail!("Incomplete or out-of-order Bitcoin checkpoint dependency"),
        }
        Ok(checkpoint)
    }

    pub fn ensure_unaffected(self, first_replaced: i64) -> anyhow::Result<()> {
        let last = self.through();
        ensure!(
            first_replaced > i64::from(last.height),
            "Bitcoin recovery stopped at {first_replaced}. Saved work depends on block {} ({}). Preserve the recovery marker and reconcile.",
            last.height,
            last.hash
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct ViaBtcL1BlockDetails {
    pub number: L1BatchNumber,
    pub timestamp: i64,
    pub hash: Option<Vec<u8>>,
    pub commit_tx_id: Txid,
    pub reveal_tx_id: Txid,
    pub blob_id: String,
    pub prev_l1_batch_hash: Option<Vec<u8>>,
}

impl std::fmt::Debug for ViaBtcL1BlockDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViaBtcBlockDetails")
            .field("number", &self.number)
            .field("timestamp", &self.timestamp)
            .field("blob_id", &self.blob_id)
            .field("commit_tx_id", &self.commit_tx_id)
            .field("reveal_tx_id", &self.reveal_tx_id)
            .field("hash", &self.hash)
            .field("prev_l1_batch_hash", &self.prev_l1_batch_hash)
            .finish()
    }
}
