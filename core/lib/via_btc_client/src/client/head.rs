//! One answer to "which Bitcoin block may Via act on" for every actor in a process.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context};
use bitcoin::{blockdata::constants::genesis_block, BlockHash, Txid};
use tokio::sync::Mutex;
use via_reorg::Depth;
use zksync_types::btc_block::{BitcoinBlock, ScanCheckpoint};

use super::{chain::ActiveHeader, BitcoinClient};
use crate::{traits::BitcoinOps, types::BitcoinError};

/// Work that repeats on a timer may start from an answer this old. Every irreversible step asks again.
pub const HEAD_MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
struct Link {
    block: BitcoinBlock,
    parent: BlockHash,
    bits: u32,
}

/// Bitcoin's tip and every block down to the highest one with enough work above it.
#[derive(Debug, Clone)]
pub struct Head(Arc<[Link]>);

impl Head {
    pub fn tip(&self) -> BitcoinBlock {
        self.0[0].block
    }

    pub fn settled(&self) -> BitcoinBlock {
        self.0[self.0.len() - 1].block
    }

    /// Only blocks between the settled block and the tip are known here.
    pub fn contains(&self, block: BitcoinBlock) -> bool {
        self.0.iter().any(|link| link.block == block)
    }

    /// A saved position may justify new work only while it is the settled block itself.
    /// A lower position can miss a wallet rotation. A later proposal it relied on must still exist.
    pub fn is_at(&self, saved: ScanCheckpoint) -> bool {
        self.settled() == saved.block && saved.required.map_or(true, |block| self.contains(block))
    }

    /// Builds a chain from the tip down to the settled block without Bitcoin.
    pub fn for_tests(blocks: impl IntoIterator<Item = BitcoinBlock>) -> Self {
        Self(blocks.into_iter().map(|block| Link { block, parent: block.hash, bits: 0 }).collect())
    }
}

/// What Bitcoin knows about a transaction. A failed lookup is an error and proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inclusion {
    Mined(BitcoinBlock),
    InMempool,
    /// The transaction was never published, was dropped or lost its block to a fork.
    Missing,
}

/// Clients of one process share this, so a new block costs one header request for all of them.
#[derive(Debug)]
pub(super) struct SharedHead {
    /// A missing depth must fail. Any default could let an actor sign on an unsettled block.
    depth: Option<Depth>,
    latest: Mutex<Option<(Instant, Head)>>,
}

impl SharedHead {
    pub(super) fn new(depth: Option<Depth>) -> Arc<Self> {
        Arc::new(Self { depth, latest: Mutex::default() })
    }
}

impl BitcoinClient {
    /// Testnet4 has its own rule, because a number of blocks says nothing about the work in them.
    pub fn with_confirmations(mut self, confirmations: u32) -> Self {
        let depth = match self.config.network() {
            bitcoin::Network::Testnet4 => Depth::TESTNET4,
            _ => Depth::Blocks(confirmations),
        };
        self.shared_head = SharedHead::new(Some(depth));
        self
    }

    pub fn sharing_head_with(mut self, other: &Self) -> Self {
        self.shared_head = other.shared_head.clone();
        self
    }

    pub(super) async fn read_head(&self, max_age: Duration) -> anyhow::Result<Head> {
        let depth =
            self.shared_head.depth.context("This Bitcoin client has no confirmation depth")?;
        // Regtest mines on demand, so an older answer would only delay local work.
        let max_age = match self.config.network() {
            bitcoin::Network::Regtest => Duration::ZERO,
            _ => max_age,
        };
        let asked = Instant::now();
        let mut latest = self.shared_head.latest.lock().await;
        // An answer read after this call began is fresh enough for any age.
        if let Some((read, head)) = &*latest {
            if *read + max_age >= asked {
                return Ok(head.clone());
            }
        } else {
            self.check_network().await?;
        }
        let read = Instant::now();
        let known = latest.as_ref().map(|(_, head)| head.0.clone()).unwrap_or_default();
        let mut chain: Vec<Link> = Vec::new();
        let mut above = 0;
        let mut next = self.rpc.get_best_block_hash().await?;
        loop {
            let link = match known.iter().find(|link| link.block.hash == next) {
                Some(link) => *link,
                None => {
                    let height = chain.last().map(|child| child.block.height - 1);
                    let raw = self.rpc.get_block_header_info(&next).await?;
                    let header = ActiveHeader::check(&raw, next, height)?;
                    // Every answer must describe the chain that this walk started from.
                    let tip = chain.first().map_or(header.block.height, |tip| tip.block.height);
                    let child = chain.last().map(|child| child.block.hash);
                    ensure!(
                        header.tip == tip && header.next == child,
                        "Bitcoin's chain changed during the check. Retry."
                    );
                    Link { block: header.block, parent: header.parent, bits: header.bits }
                }
            };
            chain.push(link);
            if above >= depth.required() {
                break;
            }
            ensure!(link.block.height > 1, "No Bitcoin block is settled yet");
            above += u32::from(depth.counts(link.block.height, link.bits));
            next = link.parent;
        }
        let head = Head(chain.into());
        *latest = Some((read, head.clone()));
        Ok(head)
    }

    // An unknown network name falls back to regtest, which would count every testnet4 block.
    // Bitcoin Core also rejects stored chain data missing the configured network's genesis block.
    // https://github.com/bitcoin/bitcoin/blob/d82283950f5ff3b2116e705f931c6e89e5fdd0be/src/node/chainstate.cpp#L70-L74
    async fn check_network(&self) -> anyhow::Result<()> {
        let network = self.config.network();
        let expected = genesis_block(network).block_hash();
        let actual = self.rpc.get_block_hash(0).await?;
        ensure!(
            actual == expected,
            "Bitcoin block zero is {actual}, but the configured network {network} starts at {expected}"
        );
        Ok(())
    }

    pub async fn inclusion(&self, txid: &Txid) -> anyhow::Result<Inclusion> {
        let info = match self.rpc.get_raw_transaction_info(txid).await {
            Err(BitcoinError::UnknownTransaction(_)) => return Ok(Inclusion::Missing),
            reply => reply?,
        };
        ensure!(info.txid == *txid, "Bitcoin returned a different transaction for {txid}");
        let Some(hash) = info.blockhash else { return Ok(Inclusion::InMempool) };
        // The index still names a block that a fork removed.
        if info.confirmations == Some(0) {
            return Ok(Inclusion::Missing);
        }
        let raw = self.rpc.get_block_header_info(&hash).await?;
        Ok(Inclusion::Mined(ActiveHeader::check(&raw, hash, None)?.block))
    }

    pub(super) async fn has_settled(&self, txid: &Txid) -> anyhow::Result<bool> {
        let block = match self.inclusion(txid).await? {
            Inclusion::Mined(block) => block,
            Inclusion::InMempool => return Ok(false),
            Inclusion::Missing => return Err(BitcoinError::UnknownTransaction(*txid).into()),
        };
        // Most polls end here without another request.
        if block.height > self.head(HEAD_MAX_AGE).await?.settled().height {
            return Ok(false);
        }
        let settled = self.head(Duration::ZERO).await?.settled();
        // A fork can replace the block after the lookup, so its height alone proves nothing.
        Ok(block == settled
            || (block.height < settled.height && self.block_at(block.height).await? == block))
    }

    /// Checks a finished scan just before it commits.
    /// As many blocks as the depth requires would have to disappear and return within one scan to pass this unseen.
    pub async fn confirm_scan(
        &self,
        saved: ScanCheckpoint,
        next: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        let head = self.head(Duration::ZERO).await?;
        let (settled, last) = (head.settled(), next.block);
        ensure!(
            settled.height >= last.height,
            "Bitcoin block {} is no longer deep enough. Retry the scan.",
            last.height
        );
        if head.contains(last) && next.required.map_or(true, |block| head.contains(block)) {
            return Ok(());
        }
        self.confirm_progress(Some(saved), next).await
    }
}
