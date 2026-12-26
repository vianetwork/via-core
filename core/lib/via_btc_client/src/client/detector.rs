//! Detectors remember parent links. Each poll checks active membership again.
use std::{collections::BTreeMap, ops::RangeBounds, sync::Mutex};

use anyhow::{ensure, Context};
use bitcoin::BlockHash;
use futures::future::join_all;
pub use via_reorg::reorg_window_start;
use via_reorg::{scan_for_reorg, ReorgScan};
use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};

use super::{
    chain::{checked_parent, ActiveHeader},
    BitcoinClient,
};

#[derive(Debug, Default)]
pub struct DetectorWindow {
    linked: Vec<(i64, BlockHash)>,
}

pub enum HeaderUpdate {
    /// Only a proved conflict with saved work must survive a failed detector commit.
    ReplacedFrom {
        height: i64,
        displaced: Option<BitcoinBlock>,
    },
    Append(Vec<(i64, BlockHash)>),
}

#[derive(Default)]
struct Observations {
    hashes: BTreeMap<i64, BlockHash>,
    displaced: Option<BitcoinBlock>,
}

struct Check<'a> {
    client: &'a BitcoinClient,
    concurrency: usize,
    /// Every saved block and later dependency, lowest first.
    saved: Vec<BitcoinBlock>,
    seen: Mutex<Observations>,
}

impl Check<'_> {
    // Two active replies that disagree below a saved block cannot both be its ancestors.
    // Only Bitcoin replies enter this comparison. A stale local row alone proves nothing.
    fn observe(&self, height: i64, hash: BlockHash) {
        let Some(&block) = self.saved.iter().find(|b| i64::from(b.height) >= height) else {
            return;
        };
        let mut seen = self.seen.lock().unwrap();
        let expected = if height == i64::from(block.height) {
            block.hash
        } else {
            *seen.hashes.entry(height).or_insert(hash)
        };
        if hash != expected && seen.displaced.map_or(true, |earlier| block.height < earlier.height)
        {
            seen.displaced = Some(block);
        }
    }

    fn displaced(&self) -> Option<BitcoinBlock> {
        self.seen.lock().unwrap().displaced
    }

    async fn read(&self, h: i64, hint: Option<BlockHash>) -> anyhow::Result<ActiveHeader> {
        let height = u32::try_from(h)?;
        let hash = match hint {
            Some(hash) => hash,
            None => {
                let hash = self.client.block_at(height).await?.hash;
                self.observe(h, hash);
                hash
            }
        };
        let raw = self.client.rpc.get_block_header_info(&hash).await?;
        // An inactive saved block still proves its own parent, even on a detector's first poll.
        if raw.confirmations == -1
            && raw.hash == hash
            && raw.height == height as usize
            && self.saved.contains(&BitcoinBlock { height, hash })
        {
            self.observe(h - 1, checked_parent(&raw)?);
        }
        let header = ActiveHeader::check(&raw, hash, Some(height))?;
        self.observe(h - 1, header.parent);
        self.observe(h, hash);
        if let Some(next) = header.checked_successor()? {
            self.observe(h + 1, next);
        }
        Ok(header)
    }

    async fn headers(
        &self,
        requests: impl Iterator<Item = (i64, Option<BlockHash>)>,
    ) -> anyhow::Result<Vec<ActiveHeader>> {
        let mut requests = requests.peekable();
        let mut headers = Vec::new();
        while requests.peek().is_some() {
            let group = join_all(
                requests.by_ref().take(self.concurrency).map(|(h, hint)| self.read(h, hint)),
            )
            .await;
            // A failed request cannot erase a displacement observed by a sibling request.
            if let Some(block) = self.displaced() {
                return Err(block.replaced());
            }
            for header in group {
                headers.push(header?);
            }
        }
        Ok(headers)
    }

    // A reader can wait far behind the detector or depend on a block beyond its last header.
    async fn recheck(&self, heights: impl RangeBounds<i64>) -> anyhow::Result<()> {
        let saved: Vec<_> = self
            .saved
            .iter()
            .map(|block| i64::from(block.height))
            .filter(|height| heights.contains(height))
            .map(|height| (height, None))
            .collect();
        self.headers(saved.into_iter()).await?;
        Ok(())
    }
}

impl DetectorWindow {
    /// Each detector supplies its current rows and scan positions under its own reader lock.
    /// Saved blocks outside those rows are checked by height.
    pub async fn check(
        &mut self,
        client: &BitcoinClient,
        config: &ViaReorgDetectorConfig,
        range: std::ops::RangeInclusive<i64>,
        stored: &[(i64, String)],
        saved: impl IntoIterator<Item = ScanCheckpoint>,
    ) -> anyhow::Result<HeaderUpdate> {
        let (first, last) = (*range.start(), *range.end());
        let mut saved: Vec<_> =
            saved.into_iter().flat_map(|s| [Some(s.block), s.required]).flatten().collect();
        saved.sort_by_key(|block| block.height);
        saved.dedup();
        let check = Check {
            client,
            saved,
            concurrency: config.max_concurrent_fetches(),
            seen: Mutex::default(),
        };
        check.recheck(..first).await?;
        let tip = match self.prove(&check, stored, first, last).await {
            Ok(tip) => tip,
            Err(_) => {
                // Only a previously proved path ending at a saved hash can identify its ancestors.
                // Compare replies already received as well as those from the fallback below.
                if let Some(anchor) = check.saved.iter().rev().find_map(|block| {
                    self.linked.binary_search(&(i64::from(block.height), block.hash)).ok()
                }) {
                    for &(height, hash) in &self.linked[..anchor] {
                        check.observe(height, hash);
                    }
                }
                // A node may no longer know an orphan. Height reads establish the earliest mismatch.
                let current = client
                    .fetch_hashes(range, check.concurrency, |h, hash| check.observe(h, hash))
                    .await
                    .map_err(|err| match check.displaced() {
                        Some(block) => {
                            tracing::warn!("{err:#}");
                            err.context(ReplacedBlock(block))
                        }
                        None => err,
                    })?;
                let fork = match scan_for_reorg(stored, &current) {
                    ReorgScan::ReorgAt(h) => Some(h),
                    ReorgScan::SparseAt(h) => {
                        if let Some(block) = check.displaced() {
                            return Err(block.replaced());
                        }
                        anyhow::bail!("Incomplete Bitcoin comparison at {h} in {first}..={last}. Check stored hash.")
                    }
                    ReorgScan::NoReorg => None,
                };
                let replaced = check.displaced();
                if let Some(height) =
                    fork.into_iter().chain(replaced.map(|b| i64::from(b.height))).min()
                {
                    if let Some(block) = replaced.filter(|_| height > last) {
                        return Err(block.replaced());
                    }
                    return Ok(HeaderUpdate::ReplacedFrom { height, displaced: replaced });
                }
                let row = *current.last().context("Missing detector tip")?;
                let tip = check.headers(std::iter::once((last, Some(row.1)))).await?.remove(0);
                self.linked.clear();
                self.linked.push(row);
                tip
            }
        };

        let end = i64::from(tip.tip).min(last + 1 + config.block_limit());
        let mut blocks = Vec::new();
        if let Some(first) = tip.next {
            // Overlap every pair of new headers at one hash. A fork cannot splice the append.
            if (end - last) % 2 == 1 {
                blocks.push((last + 1, first));
            }
            let centers = (last + 1 + blocks.len() as i64..end)
                .step_by(2)
                .map(move |h| (h, (h == last + 1).then_some(first)));
            for header in check.headers(centers).await? {
                let h = i64::from(header.block.height);
                let previous = blocks.last().map_or(tip.block.hash, |(_, hash)| *hash);
                ensure!(header.parent == previous, "Bitcoin parent changed at {h}");
                let next = header.next.context("Bitcoin tip fell while appending headers")?;
                blocks.extend([(h, header.block.hash), (h + 1, next)]);
            }
        }
        check.recheck(end + 1..).await?;
        self.linked.extend_from_slice(&blocks);
        let discard = self.linked.len().saturating_sub(config.reorg_window() as usize);
        self.linked.drain(..discard);
        Ok(HeaderUpdate::Append(blocks))
    }

    async fn prove(
        &mut self,
        check: &Check<'_>,
        stored: &[(i64, String)],
        start: i64,
        last: i64,
    ) -> anyhow::Result<ActiveHeader> {
        let first = stored.first().context("Empty Bitcoin window")?.0;
        // A missing bootstrap prefix is harmless unless it includes a saved height.
        let missing = start..first;
        let gap = check.saved.iter().any(|b| missing.contains(&i64::from(b.height)));
        ensure!(!gap && (first..=last).eq(stored.iter().map(|(h, _)| *h)), "Sparse Bitcoin window");
        let rows = stored
            .iter()
            .map(|(h, hash)| Ok((*h, hash.parse::<BlockHash>()?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let known = rows.iter().take_while(|row| self.linked.binary_search(row).is_ok()).count();
        // A positive header links its parent and active successor in one Core snapshot.
        let count = 1 + (rows.len() - known.max(1)) / 2;
        let centers =
            (0..rows.len()).rev().step_by(2).take(count).map(|i| (rows[i].0, Some(rows[i].1)));
        let mut headers = check.headers(centers).await?;
        for header in &headers {
            let i = (i64::from(header.block.height) - first) as usize;
            ensure!(
                i64::from(header.tip) >= last
                    && (i == 0 || rows[i - 1].1 == header.parent)
                    && (i + 1 == rows.len() || header.next == Some(rows[i + 1].1)),
                "Unlinked Bitcoin window"
            );
        }
        // Every row now links to an active header, so a row can contradict a saved block.
        for &(height, hash) in &rows {
            check.observe(height, hash);
        }
        if let Some(block) = check.displaced() {
            return Err(block.replaced());
        }
        self.linked = rows;
        Ok(headers.swap_remove(0))
    }
}
