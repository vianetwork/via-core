use std::{collections::BTreeMap, sync::Arc};

use anyhow::{ensure, Context};
use bitcoin::{block::Header, Block, BlockHash, CompactTarget, Txid};
use bitcoincore_rpc::json::GetBlockHeaderResult;
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use super::BitcoinClient;
use crate::{indexer::MessageParser, traits::BitcoinOps, types::FullInscriptionMessage};

// Ordinary readers keep 32 KiB of immutable links.
const CACHED_HASHES: usize = 1024;
// History can reuse up to 512 KiB across 100-block scans of a late proposal.
// The testnet bootstrap was mined 13,661 blocks after its start height, and a shorter cache would repeat that walk.
const HISTORY_CACHED_HASHES: usize = 16_384;

// Grow long walks in bounded steps so a distant dependency cannot force a full allocation up front.
fn push_link<T>(links: &mut Vec<T>, link: T, remaining: u32) -> anyhow::Result<()> {
    if links.len() == links.capacity() {
        links.try_reserve_exact((remaining as usize).min(HISTORY_CACHED_HASHES))?;
    }
    links.push(link);
    Ok(())
}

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
    /// Include the bootstrap block's parent so the first stored link has a checked source.
    pub fn opening_path(&self) -> anyhow::Result<Vec<BitcoinBlock>> {
        let parent = self.block.height.checked_sub(1).context("Missing bootstrap parent")?;
        let end = self.branch.saved.map_or(self.block, ScanCheckpoint::through);
        let heights = parent..=end.height;
        let mut path = Vec::new();
        path.try_reserve_exact(heights.size_hint().0)?;
        for height in heights {
            let hash = self.branch.known(height).context("Incomplete Bitcoin bootstrap path")?;
            path.push(BitcoinBlock { height, hash });
        }
        Ok(path)
    }

    /// Detector rows can locate headers. Only Bitcoin can establish active membership.
    pub fn with_headers(mut self, rows: &[(i64, String)], tip: u32) -> Self {
        self.branch.capture = Capture::Detector(tip);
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
        let end =
            self.branch.saved.and_then(|s| s.required).context("Missing saved Bitcoin path")?;
        for (number, recorded) in rows {
            if number > i64::from(end.height) {
                break;
            }
            let height = u32::try_from(number)?;
            let hash =
                self.branch.path_hash(height).context("Missing verified Bitcoin ancestor")?;
            BitcoinBlock { height, hash }.check_detector(&recorded)?;
        }
        Ok(())
    }
}

/// A block's parents cannot change. Its membership in the active chain can.
#[derive(Debug)]
pub(super) struct SavedPath {
    end: BitcoinBlock,
    parents: Vec<BlockHash>,
}

impl SavedPath {
    // A retry can use the parents of a saved block even if its successors have changed.
    fn below(&self, block: BitcoinBlock) -> &[BlockHash] {
        if self.at(block.height) != Some(block.hash) {
            return &[];
        }
        &self.parents[(self.end.height - block.height) as usize..]
    }

    fn at(&self, height: u32) -> Option<BlockHash> {
        match self.end.height.checked_sub(height)? {
            0 => Some(self.end.hash),
            n => self.parents.get(n as usize - 1).copied(),
        }
    }

    fn at_with_tail(&self, height: u32, tail: &[BlockHash]) -> Option<BlockHash> {
        let depth = self.end.height.checked_sub(height)? as usize;
        [self.end.hash].iter().chain(&self.parents).chain(tail).nth(depth).copied()
    }
}

/// A scan can reach a saved dependency before it finishes reading proposals.
/// The entire saved path stays protected until the next checkpoint commits.
#[derive(Debug, Default)]
pub(crate) struct Branch {
    saved: Option<ScanCheckpoint>,
    tip: u32,
    path: Option<Arc<SavedPath>>,
    // Links below the cache stay local to this scan.
    uncached: Vec<BlockHash>,
    anchors: BTreeMap<u32, BlockHash>,
    // The path and anchors already record the hash at each inclusion height.
    inclusion_heights: Option<(u32, u32)>,
    capture: Capture,
    pub(crate) verified: Vec<BitcoinBlock>,
}

#[derive(Debug, Default, PartialEq)]
enum Capture {
    #[default]
    None,
    Detector(u32),
    History,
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
    fn known(&self, height: u32) -> Option<BlockHash> {
        self.path_hash(height).or_else(|| self.anchors.get(&height).copied())
    }

    fn path_hash(&self, height: u32) -> Option<BlockHash> {
        let path = self.path.as_ref()?;
        if height > self.saved?.through().height {
            return None;
        }
        path.at_with_tail(height, &self.uncached)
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
    /// A lookup by height skips newer blocks on the active side of the fork.
    /// Each parent after that must come from the exact active child just verified.
    pub async fn fork_point(
        &self,
        saved: BitcoinBlock,
        stored: &[(u32, BlockHash, BlockHash)],
    ) -> Result<BitcoinBlock, via_reorg::ForkError<anyhow::Error>> {
        use via_reorg::{common_ancestor, ForkError};

        if !stored.first().is_some_and(|&(h, hash, _)| (h, hash) == (saved.height, saved.hash)) {
            return Err(ForkError::MissingHistory);
        }
        let active = self.block_at(saved.height).await.map_err(ForkError::Source)?;
        let (height, hash) =
            common_ancestor((active.height, active.hash), stored, |height, hash| async move {
                let raw = self.rpc.get_block_header_info(&hash).await?;
                Ok(ActiveHeader::check(&raw, hash, Some(height))?.parent)
            })
            .await?;
        Ok(BitcoinBlock { height, hash })
    }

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
        self.check_branch(saved, Capture::None).await
    }

    /// Keep history's longer prefix even if this poll never starts a scan.
    /// History already stores the opening path, so the scan returns only new evidence.
    pub async fn check_history_checkpoint(
        &self,
        saved: ScanCheckpoint,
    ) -> anyhow::Result<CheckpointStatus> {
        self.check_branch(saved, Capture::History).await
    }

    async fn check_branch(
        &self,
        saved: ScanCheckpoint,
        capture: Capture,
    ) -> anyhow::Result<CheckpointStatus> {
        let branch = match self.open_path(saved, capture).await {
            Ok(branch) => branch,
            Err(err) => return Ok(CheckpointStatus::Replaced(err.downcast::<ReplacedBlock>()?.0)),
        };
        let start =
            ActiveCheckpoint { block: saved.block, tip: branch.tip, branch, hints: Vec::new() };
        Ok(CheckpointStatus::Active(start))
    }

    async fn open_path(&self, saved: ScanCheckpoint, capture: Capture) -> anyhow::Result<Branch> {
        let block = saved.block;
        let end = saved.through();
        let mut branch =
            Branch { saved: Some(saved), tip: end.height, capture, ..Branch::default() };
        branch.observe(block)?;
        branch.observe(end)?;
        let cached = self.links.try_lock().ok().and_then(|mut links| {
            if saved.required.is_none() {
                // The verifier can check both positions separately before joining their paths.
                if block.height > links.as_ref()?.end.height {
                    *links = None;
                }
                return None;
            }
            links.clone()
        });
        let cached =
            cached.as_ref().filter(|p| p.at(block.height).map_or(true, |h| h == block.hash));
        let known = cached.map(|p| p.below(end)).unwrap_or_default();
        branch.path = cached.filter(|_| !known.is_empty()).cloned();
        self.header(&mut branch, HeaderSource::Block(block)).await?;
        if saved.required.is_none() {
            return Ok(branch);
        }

        // A cached endpoint fixes its parents, but only Bitcoin can confirm it is still active.
        let first = block.height;
        let count = end.height.checked_sub(first).context("Invalid saved Bitcoin path")? as usize;
        let mut last = end;
        if let Some(&hash) = known.last() {
            last = BitcoinBlock { height: end.height - known.len() as u32, hash };
            self.header(&mut branch, HeaderSource::Block(end)).await?;
            if last.height <= first {
                return Ok(branch);
            }
        }
        let limit =
            if branch.capture == Capture::History { HISTORY_CACHED_HASHES } else { CACHED_HASHES };
        let retained = count.min(limit);
        let mut parents = Vec::new();
        let mut tail = Vec::new();
        while last.height > first {
            // A higher endpoint can join the earlier path below its first new header.
            let parent = if let Some(&hash) = cached.and_then(|p| p.below(last).first()) {
                branch.observe_link(last, hash)?;
                hash
            } else {
                self.header(&mut branch, HeaderSource::Block(last)).await?.parent
            };
            if ((end.height - last.height) as usize) < retained {
                if parents.is_empty() {
                    parents.try_reserve_exact(retained)?;
                    parents.extend_from_slice(known);
                }
                parents.push(parent);
            } else {
                push_link(&mut tail, parent, last.height - first)?;
            }
            // Release each child after checking its parent's successor.
            // Keep the endpoint and both neighbors for the final recheck.
            if end.height - last.height > 2 {
                branch.anchors.remove(&(last.height + 1));
            }
            last = BitcoinBlock { height: last.height - 1, hash: parent };
        }
        // Ancestors more than one height below cannot confirm which branch grew.
        if count > 2 {
            self.header(&mut branch, HeaderSource::Block(end)).await?;
        }
        if !parents.is_empty() {
            let path = Arc::new(SavedPath { end, parents });
            self.cache_path(path.clone());
            branch.path = Some(path);
        }
        branch.uncached = tail;
        Ok(branch)
    }

    fn cache_path(&self, path: Arc<SavedPath>) {
        let Ok(mut cached) = self.links.try_lock() else { return };
        // A concurrent shorter scan of the same endpoint cannot improve the verified prefix.
        if cached
            .as_ref()
            .is_some_and(|p| p.end == path.end && p.parents.len() >= path.parents.len())
        {
            return;
        }
        *cached = Some(path);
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
        while last.height > first {
            let header = self.header(branch, HeaderSource::Block(last)).await?;
            if let Some(child) = last.height.checked_add(1) {
                // The child has been checked against its parent's active successor.
                branch.anchors.remove(&child);
            }
            match branch.capture {
                Capture::None => {}
                Capture::Detector(tip) if last.height > tip => {}
                _ => push_link(&mut branch.verified, last, last.height - first)?,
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
        let known = branch.known(height);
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
        if branch.capture != Capture::None {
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
        let capture = std::mem::take(&mut branch.capture);
        if let Capture::Detector(tip) = capture {
            for height in (block.height..end.height.min(tip)).rev() {
                let height = height + 1;
                let hash = branch.path_hash(height).context("Missing verified Bitcoin ancestor")?;
                let remaining = height - block.height;
                push_link(&mut branch.verified, BitcoinBlock { height, hash }, remaining)?;
            }
        }
        branch.verified[scanned..].reverse();
        self.walk(branch, saved.block, first).await?;
        // A new dependency extends the stored path above its previous endpoint.
        if capture == Capture::History && last.height > end.height {
            let count = HISTORY_CACHED_HASHES.min((last.height - block.height) as usize);
            let mut parents = Vec::with_capacity(count);
            let extension = branch.verified[scanned..].iter().rev().chain([&end]);
            let prior = branch.path.iter().flat_map(|p| p.below(saved.through()));
            parents.extend(extension.skip(1).map(|b| &b.hash).chain(prior).take(count));
            ensure!(parents.len() == count, "Missing verified Bitcoin ancestor");
            self.cache_path(Arc::new(SavedPath { end: last, parents }));
        }
        Ok(ScanCheckpoint { block, required: Some(last).filter(|p| p.height > block.height) })
    }
}

#[test]
fn detector_checks_links_below_the_retained_prefix() -> anyhow::Result<()> {
    use bitcoin::hashes::Hash;

    let hash = |height| BlockHash::from_byte_array([height; 32]);
    let path = SavedPath {
        end: BitcoinBlock { height: 5, hash: hash(5) },
        parents: vec![hash(4), hash(3)],
    };
    let block = BitcoinBlock { height: 1, hash: hash(1) };
    let required = Some(BitcoinBlock { height: 4, hash: hash(4) });
    let active = ActiveCheckpoint {
        block,
        tip: 4,
        branch: Branch {
            saved: Some(ScanCheckpoint { block, required }),
            path: Some(Arc::new(path)),
            uncached: vec![hash(2), hash(1)],
            ..Branch::default()
        },
        hints: vec![],
    };
    assert_eq!(active.branch.path_hash(5), None);
    active.check_saved_headers((1..=4).map(|h| (i64::from(h), hash(h).to_string())).collect())?;
    assert!(active.check_saved_headers(vec![(2, hash(3).to_string())]).is_err());
    Ok(())
}
