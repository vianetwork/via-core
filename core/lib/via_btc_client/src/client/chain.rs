use std::{collections::BTreeMap, sync::Arc};

use anyhow::{ensure, Context};
use bitcoin::{block::Header, Block, BlockHash, CompactTarget, Txid};
use bitcoincore_rpc::json::GetBlockHeaderResult;
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use super::BitcoinClient;
use crate::{indexer::MessageParser, traits::BitcoinOps, types::FullInscriptionMessage};

#[derive(Debug)]
pub enum CheckpointStatus {
    Active(ActiveCheckpoint),
    Replaced(BitcoinBlock),
}

#[derive(Debug)]
pub struct ActiveCheckpoint {
    pub(crate) block: BitcoinBlock,
    pub(crate) branch: Branch,
    hints: Vec<(i64, BlockHash)>,
    pub tip: u32,
}

impl ActiveCheckpoint {
    /// Detector rows can locate headers. Only Bitcoin can establish active membership.
    pub fn with_headers(mut self, rows: &[(i64, String)], tip: u32) -> Self {
        self.branch.detector_tip = Some(tip);
        if rows.len() >= 3 {
            self.hints =
                rows.iter().filter_map(|(h, hash)| Some((*h, hash.parse().ok()?))).collect();
        }
        self
    }

    pub fn end_height(&self, confirmations: u64, chunk: u32) -> u32 {
        self.tip
            .saturating_sub(u32::try_from(confirmations).unwrap_or(u32::MAX))
            .min(self.block.height.saturating_add(chunk))
    }

    /// Sparse detector pages can include rows beyond the saved proposal.
    pub fn check_saved_headers(&self, rows: Vec<(i64, String)>) -> anyhow::Result<()> {
        let path = self.branch.path.as_ref().context("Missing saved Bitcoin path")?;
        for (number, recorded) in rows {
            if number > i64::from(path.end.height) {
                break;
            }
            let height = u32::try_from(number)?;
            let hash = path.at(height).context("Missing verified Bitcoin ancestor")?;
            BitcoinBlock { height, hash }.check_detector(&recorded)?;
        }
        Ok(())
    }
}

/// A block's parents cannot change. Its membership in the active chain can.
#[derive(Debug, Clone)]
pub(super) struct SavedPath {
    end: BitcoinBlock,
    descending: Vec<BlockHash>,
}

impl SavedPath {
    fn at(&self, height: u32) -> Option<BlockHash> {
        self.descending.get(self.end.height.checked_sub(height)? as usize).copied()
    }
}

/// A scan can reach a saved dependency before it finishes reading proposals.
/// The entire saved path stays protected until the next checkpoint commits.
#[derive(Debug, Default)]
pub(crate) struct Branch {
    saved: Option<ScanCheckpoint>,
    tip: u32,
    path: Option<Arc<SavedPath>>,
    anchors: BTreeMap<u32, BlockHash>,
    // The path and anchors already record the hash at each inclusion height.
    inclusion_heights: Option<(u32, u32)>,
    detector_tip: Option<u32>,
    pub(crate) verified: Vec<BitcoinBlock>,
}

enum HeaderSource {
    Block(BitcoinBlock),
    Transaction { hash: BlockHash, confirmed: bool },
}

pub(super) struct ActiveHeader {
    pub block: BitcoinBlock,
    pub parent: BlockHash,
    pub next: Option<BlockHash>,
    pub tip: u32,
}

pub(super) fn checked_parent(raw: &GetBlockHeaderResult) -> anyhow::Result<BlockHash> {
    let header = Header {
        version: raw.version,
        prev_blockhash: raw.previous_block_hash.context("Missing Bitcoin parent")?,
        merkle_root: raw.merkle_root,
        time: raw.time.try_into()?,
        bits: CompactTarget::from_unprefixed_hex(&raw.bits)?,
        nonce: raw.nonce,
    };
    ensure!(header.block_hash() == raw.hash, "Invalid Bitcoin header for {}", raw.hash);
    Ok(header.prev_blockhash)
}

impl ActiveHeader {
    pub(super) fn check(
        raw: &GetBlockHeaderResult,
        hash: BlockHash,
        expected: Option<u32>,
    ) -> anyhow::Result<Self> {
        let height = u32::try_from(raw.height)?;
        ensure!(
            raw.hash == hash && expected.unwrap_or(height) == height && raw.confirmations > 0,
            "Inconsistent Bitcoin header for {hash} at {height}"
        );
        let parent = checked_parent(raw)?;
        let tip =
            height.checked_add(raw.confirmations as u32 - 1).context("Bitcoin tip overflow")?;
        Ok(Self { block: BitcoinBlock { height, hash }, parent, next: raw.next_block_hash, tip })
    }

    // The parent is committed by the header, but the successor is a separate claim about the active tip.
    pub(super) fn checked_successor(&self) -> anyhow::Result<Option<BlockHash>> {
        let height = self.block.height;
        ensure!(
            (self.tip == height) == self.next.is_none(),
            "Inconsistent Bitcoin successor at {height}"
        );
        Ok(self.next)
    }
}

impl Branch {
    fn path_hash(&self, height: u32) -> Option<BlockHash> {
        self.path.as_ref()?.at(height)
    }

    fn observe(&mut self, block: BitcoinBlock) -> anyhow::Result<()> {
        let BitcoinBlock { height, hash } = block;
        let known =
            self.path_hash(height).unwrap_or_else(|| *self.anchors.entry(height).or_insert(hash));
        if known == hash {
            return Ok(());
        }
        // A saved block has only one ancestor at each lower height.
        if let Some(saved) = self.saved {
            if height <= saved.block.height {
                return Err(saved.block.replaced());
            }
            if height <= saved.through().height {
                return Err(saved.through().replaced());
            }
        }
        anyhow::bail!("Bitcoin inclusions are on different branches at {height}")
    }
}

impl BitcoinClient {
    pub async fn check_restart(
        &self,
        saved: ScanCheckpoint,
        config: &zksync_config::ViaBtcWatchConfig,
        first_replaced: Option<i64>,
    ) -> anyhow::Result<ScanCheckpoint> {
        if let Some(height) = first_replaced {
            saved.ensure_unaffected(height)?;
        }
        let height = saved.block.height;
        ensure!(
            !config.restart_indexing || config.start_l1_block_number == height,
            "Cannot move Bitcoin checkpoint {height} by height alone. Preserve the store and reconcile."
        );
        match self.check_checkpoint(saved).await? {
            CheckpointStatus::Active(_) => Ok(saved),
            CheckpointStatus::Replaced(block) => Err(block.replaced()),
        }
    }

    /// Missing evidence pauses the reader. A different active block proves displacement.
    pub async fn check_checkpoint(
        &self,
        saved: ScanCheckpoint,
    ) -> anyhow::Result<CheckpointStatus> {
        match self.active_checkpoint(saved).await {
            Ok(active) => Ok(CheckpointStatus::Active(active)),
            Err(err) => Ok(CheckpointStatus::Replaced(err.downcast::<ReplacedBlock>()?.0)),
        }
    }

    async fn active_checkpoint(&self, saved: ScanCheckpoint) -> anyhow::Result<ActiveCheckpoint> {
        let block = saved.block;
        let end = saved.through();
        let mut branch = Branch { saved: Some(saved), tip: end.height, ..Branch::default() };
        branch.observe(block)?;
        branch.observe(end)?;
        if let Ok(mut cached) = self.links.try_lock() {
            if saved.required.is_none() {
                *cached = None;
            } else {
                branch.path = cached
                    .as_ref()
                    .filter(|p| p.end == end && p.at(block.height) == Some(block.hash))
                    .cloned();
            }
        }
        self.header(&mut branch, HeaderSource::Block(block)).await?;
        if branch.path.is_some() {
            self.header(&mut branch, HeaderSource::Block(end)).await?;
        } else if saved.required.is_some() {
            branch.path = Some(Arc::new(SavedPath { end, descending: Vec::new() }));
            self.walk(&mut branch, end, block.height).await?;
            // Ancestors more than one height below cannot confirm which branch grew.
            if end.height.saturating_sub(block.height) > 2 {
                self.header(&mut branch, HeaderSource::Block(end)).await?;
            }
            // Retain at most 32 KiB of hashes per client. Longer paths remain valid for this scan.
            if let Some(path) = &branch.path {
                if path.descending.capacity() <= 1024 {
                    if let Ok(mut cached) = self.links.try_lock() {
                        *cached = Some(path.clone());
                    }
                }
            }
        }
        Ok(ActiveCheckpoint { block, tip: branch.tip, branch, hints: Vec::new() })
    }

    async fn header(
        &self,
        branch: &mut Branch,
        source: HeaderSource,
    ) -> anyhow::Result<ActiveHeader> {
        let (hash, expected) = match source {
            HeaderSource::Block(block) => (block.hash, Some(block.height)),
            HeaderSource::Transaction { hash, .. } => (hash, None),
        };
        let raw = match self.rpc.get_block_header_info(&hash).await {
            Ok(raw) => raw,
            Err(err) => {
                // Nodes may lack orphaned headers after switching branches.
                if let Some(height) =
                    expected.filter(|h| branch.saved.is_some_and(|s| *h <= s.through().height))
                {
                    if let Ok(active) = self.block_at(height).await {
                        branch.observe(active)?;
                    }
                }
                return Err(err.into());
            }
        };
        if raw.confirmations == -1
            && raw.hash == hash
            && expected.map_or(true, |h| raw.height == h as usize)
        {
            let height = u32::try_from(raw.height)?;
            // An inactive header can prove its parent but never an active successor.
            // Only a saved block has an independently known height if its header is malformed.
            let parent = match source {
                HeaderSource::Transaction { confirmed: true, .. } => Some(checked_parent(&raw)?),
                HeaderSource::Block(_)
                    if branch.saved.is_some_and(|s| height <= s.through().height) =>
                {
                    checked_parent(&raw).ok()
                }
                _ => None,
            };
            if let Some(parent) = parent {
                branch.observe_link(BitcoinBlock { height, hash }, parent)?;
            }
            // Core can know a header above its active tip. Only a different active hash proves replacement.
            let active = self.block_at(height).await.with_context(|| {
                format!("Cannot verify Bitcoin block {hash} at height {height}. Check node synchronization.")
            })?;
            branch.observe(active)?;
            ensure!(active.hash != hash, "Block {hash} became active again. Retry the scan.");
            anyhow::bail!("Block {hash} is not on the active chain. Retry the scan.");
        }

        let header = ActiveHeader::check(&raw, hash, expected)?;
        branch.observe_header(&header)?;
        Ok(header)
    }
}

impl Branch {
    fn observe_link(&mut self, block: BitcoinBlock, parent: BlockHash) -> anyhow::Result<()> {
        // Check the lowest height first so a conflict in new work cannot mask a saved replacement.
        if let Some(height) = block.height.checked_sub(1) {
            self.observe(BitcoinBlock { height, hash: parent })?;
        }
        self.observe(block)
    }

    fn observe_header(&mut self, header: &ActiveHeader) -> anyhow::Result<()> {
        self.observe_link(header.block, header.parent)?;
        if let Some(hash) = header.checked_successor()? {
            let height = header.block.height + 1;
            self.observe(BitcoinBlock { height, hash })?;
        }
        // A shorter tip can invalidate admission even when every hash in this reply matches.
        // Check for displacement first so a retry cannot hide a confirmed replacement.
        let tip = header.tip;
        ensure!(tip >= self.tip, "Bitcoin tip {tip} is below {}. Retry the scan.", self.tip);
        self.tip = tip;
        Ok(())
    }
}

impl BitcoinClient {
    // Reading the endpoints separately cannot prove ancestry across a switch and a switch back.
    async fn walk(
        &self,
        branch: &mut Branch,
        mut last: BitcoinBlock,
        first: u32,
    ) -> anyhow::Result<()> {
        let opening = branch.saved.and_then(|s| s.required) == Some(last);
        while last.height > first {
            let header = self.header(branch, HeaderSource::Block(last)).await?;
            if opening {
                let path = Arc::make_mut(branch.path.as_mut().expect("opening a saved path"));
                path.descending.push(last.hash);
                branch.anchors.remove(&last.height);
                if last.height == first + 1 {
                    path.descending.push(header.parent);
                }
            } else if let Some(child) = last.height.checked_add(1) {
                // In the final walks the child has now been checked against its parent's active successor.
                branch.anchors.remove(&child);
                if branch.detector_tip.is_some_and(|tip| last.height <= tip) {
                    branch.verified.push(last);
                }
            }
            last = BitcoinBlock { height: last.height - 1, hash: header.parent };
        }
        Ok(())
    }

    // One active header names three consecutive blocks. A missing or stale hint proves nothing.
    async fn neighbors(
        &self,
        branch: &mut Branch,
        height: u32,
        hint: Option<BlockHash>,
    ) -> anyhow::Result<Option<BlockHash>> {
        let hash = match hint {
            Some(hash) => hash,
            None => {
                let Ok(block) = self.block_at(height).await else { return Ok(None) };
                branch.observe(block)?;
                block.hash
            }
        };
        let Ok(raw) = self.rpc.get_block_header_info(&hash).await else { return Ok(None) };
        let Ok(header) = ActiveHeader::check(&raw, hash, Some(height)) else { return Ok(None) };
        branch.observe_header(&header)?;
        Ok(Some(header.parent))
    }

    pub(crate) async fn next_block(
        &self,
        start: &mut ActiveCheckpoint,
        last: BitcoinBlock,
        end: u32,
    ) -> anyhow::Result<(BitcoinBlock, Block)> {
        let height = last.height + 1;
        let branch = &mut start.branch;
        // Check the first block beyond a saved dependency by height even if we saw a successor.
        let boundary = branch.saved.is_some_and(|s| s.required == Some(last));
        let known = branch.path_hash(height).or_else(|| branch.anchors.get(&height).copied());
        let remaining = end - last.height;
        let hash = match known {
            _ if boundary => None,
            Some(hash) => Some(hash),
            // Leave a single spare lookup at the front. An early wallet change then costs no lookahead.
            None if remaining >= 3 && remaining % 3 != 1 => {
                let middle = height + 1;
                let hint = start
                    .hints
                    .binary_search_by_key(&i64::from(middle), |r| r.0)
                    .ok()
                    .map(|i| start.hints[i].1);
                let parent = self.neighbors(branch, middle, hint).await?;
                if hint.is_some() && parent.is_none() {
                    // One stale branch can otherwise cost a full set of RPC retries at every probe.
                    start.hints.clear();
                }
                parent
            }
            None => None,
        };
        let block = match hash {
            Some(hash) => BitcoinBlock { height, hash },
            None => self.block_at(height).await?,
        };
        let body = self.checked_block(branch, block).await?;
        if branch.detector_tip.is_some() {
            branch.verified.push(block);
        }
        Ok((block, body))
    }

    /// Check the end of the proved path after staging effects, immediately before commit.
    pub async fn confirm_checkpoint(&self, checkpoint: ScanCheckpoint) -> anyhow::Result<()> {
        self.confirm_progress(None, checkpoint, 0).await
    }

    /// Losing a staged block only aborts this scan. Losing saved evidence also prevents a restart.
    pub async fn confirm_progress(
        &self,
        saved: Option<ScanCheckpoint>,
        next: ScanCheckpoint,
        minimum_tip: u64,
    ) -> anyhow::Result<()> {
        let last = next.through();
        // Separate tip and hash reads could describe different chains.
        if minimum_tip > u64::from(last.height) {
            let mut check = Branch { saved, tip: minimum_tip.try_into()?, ..Branch::default() };
            check.observe(last)?;
            self.header(&mut check, HeaderSource::Block(last)).await?;
            return Ok(());
        }
        let active = self.rpc.get_block_hash(last.height.into()).await?;
        if active != last.hash {
            if Some(last) == saved.map(ScanCheckpoint::through) {
                return Err(last.replaced());
            }
            anyhow::bail!("Bitcoin block {} replaced by {active}", last.hash);
        }
        Ok(())
    }

    pub(crate) async fn block_at(&self, height: u32) -> anyhow::Result<BitcoinBlock> {
        let hash = self.rpc.get_block_hash(height.into()).await?;
        Ok(BitcoinBlock { height, hash })
    }

    // The transaction ID omits witness data, including the proposed wallet addresses.
    // Adapted from Via's block checks (verify parents separately when linking blocks across a scan).
    // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_btc_client/src/traits.rs#L151-L164
    async fn checked_block(
        &self,
        branch: &mut Branch,
        expected: BitcoinBlock,
    ) -> anyhow::Result<Block> {
        let BitcoinBlock { height, hash } = expected;
        let block = self.rpc.get_block_by_hash(&hash).await?;
        ensure!(block.block_hash() == hash, "Invalid Bitcoin block body for {hash}");
        // A bad body cannot undo a replacement already proved by the header.
        branch
            .observe_link(expected, block.header.prev_blockhash)
            .with_context(|| format!("Bitcoin parent changed at {height}"))?;
        // rust-bitcoin skips the commitment check if every witness was stripped.
        // A BIP141 commitment in the coinbase still requires the reserved value.
        let stripped = block.coinbase().is_some_and(|tx| {
            tx.input.iter().all(|i| i.witness.is_empty())
                && tx.output.iter().any(|o| {
                    let script = o.script_pubkey.as_bytes();
                    script.len() >= 38 && script.starts_with(b"\x6a\x24\xaa\x21\xa9\xed")
                })
        });
        ensure!(
            !stripped && block.check_merkle_root() && block.check_witness_commitment(),
            "Invalid Bitcoin block body for {hash}"
        );
        Ok(block)
    }

    /// Verify a single inscription for a consumer that checks the inclusion against its own headers.
    pub async fn mined_inscription(
        &self,
        txid: Txid,
    ) -> anyhow::Result<(BitcoinBlock, Option<FullInscriptionMessage>)> {
        let (block, messages) = self.mined_messages(&mut Branch::default(), txid, None).await?;
        Ok((block, messages.into_iter().next()))
    }

    // Parse mined bytes because transaction lookup alone proves neither inclusion nor witness identity.
    // Adapted from Via's transaction lookup (compare witness IDs to catch a changed proposal).
    // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_btc_client/src/client/mod.rs#L52-L93
    pub(crate) async fn mined_messages(
        &self,
        branch: &mut Branch,
        txid: Txid,
        approval: Option<&Block>,
    ) -> anyhow::Result<(BitcoinBlock, Vec<FullInscriptionMessage>)> {
        // Release the verbose transaction before fetching its block.
        let (source, wtxid) = {
            let info = self.rpc.get_raw_transaction_info(&txid).await?;
            ensure!(info.txid == txid, "Bitcoin returned a different transaction for {txid}");
            let hash = info.blockhash.context("Transaction has no block inclusion")?;
            let confirmed = info.confirmations.is_some_and(|count| count > 0);
            (HeaderSource::Transaction { hash, confirmed }, info.hash)
        };
        let inclusion = self.header(branch, source).await?.block;
        let hash = inclusion.hash;
        let fetched;
        let block = match approval {
            Some(body) if body.block_hash() == hash => body,
            _ => {
                fetched = self.checked_block(branch, inclusion).await?;
                &fetched
            }
        };
        let tx = block
            .txdata
            .iter()
            .find(|tx| tx.compute_txid() == txid)
            .context("Transaction missing from the reported block")?;
        ensure!(tx.compute_wtxid() == wtxid, "Transaction witness differs from block {hash}");
        let height = inclusion.height;
        let messages =
            MessageParser::new(self.get_network()).parse_system_transaction(tx, height, None);
        let (first, last) = branch.inclusion_heights.unwrap_or((height, height));
        branch.inclusion_heights = Some((first.min(height), last.max(height)));
        Ok((inclusion, messages))
    }

    /// Scanned bodies and the opening walk already link all blocks between the saved position and the higher endpoint.
    /// Prove the missing links on either side before keeping only the furthest outstanding dependency.
    pub(crate) async fn bind_inclusions(
        &self,
        branch: &mut Branch,
        block: BitcoinBlock,
    ) -> anyhow::Result<ScanCheckpoint> {
        branch.observe(block)?;
        let saved = branch.saved.unwrap_or(ScanCheckpoint::at(block.height, block.hash));
        let end = saved.required.filter(|p| p.height > block.height).unwrap_or(block);
        let (first, height) = branch.inclusion_heights.unwrap_or((saved.block.height, end.height));
        let last = if height > end.height {
            let hash =
                *branch.anchors.get(&height).context("Missing verified Bitcoin inclusion")?;
            BitcoinBlock { height, hash }
        } else {
            end
        };
        let scanned = branch.verified.len();
        self.walk(branch, last, end.height).await?;
        // Detector rows may arrive between scans of one saved path.
        if let Some(tip) = branch.detector_tip.take() {
            for height in (block.height..end.height.min(tip)).rev() {
                let height = height + 1;
                let hash = branch.path_hash(height).context("Missing verified Bitcoin ancestor")?;
                branch.verified.push(BitcoinBlock { height, hash });
            }
            branch.verified[scanned..].reverse();
        }
        self.walk(branch, saved.block, first).await?;
        Ok(ScanCheckpoint { block, required: Some(last).filter(|p| p.height > block.height) })
    }
}
