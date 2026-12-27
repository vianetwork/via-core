use std::ops::RangeInclusive;

use super::*;

/// Both branches contain this block and its payment.
const COMMON: u32 = 2;

impl Fixture {
    /// Poll until `tip` is saved, however many blocks one poll reads.
    async fn scan_to(&self, tip: BitcoinBlock) -> anyhow::Result<()> {
        let reader = self.reader(&self.server.url("catch-up"));
        for _ in 0..10 {
            let more = reader.loop_iteration(self.pool.connection().await?).await?;
            let saved = self.position().await?.block;
            assert_eq!(more, saved.height < tip.height, "saved {saved:?}, tip {tip:?}");
            if saved == tip {
                return Ok(());
            }
        }
        anyhow::bail!("History did not reach Bitcoin block {}", tip.height)
    }

    pub(super) async fn payments(&self, table: &str) -> anyhow::Result<Vec<(i64, String)>> {
        let query =
            format!("SELECT block_number, encode(tx_id, 'hex') FROM {table} ORDER BY block_number");
        let mut storage = self.pool.connection().await?;
        Ok(sqlx::query_as(&query).fetch_all(storage.conn()).await?)
    }
}

/// Saved history after Bitcoin replaced its newest blocks.
struct Fork {
    fixture: Fixture,
    new_tip: BitcoinBlock,
    original: Vec<(i64, String)>,
    replacement: Vec<(i64, String)>,
}

impl Fork {
    /// Bitcoin replaces the last `displaced` saved blocks and ends `growth` blocks higher.
    async fn new(displaced: u32, growth: u32) -> anyhow::Result<Self> {
        let (mut chain, genesis, wallets) = bootstrapped_chain();
        let [kept, dropped, moved, added] = [1, 2, 3, 4].map(|n| deposit(&wallets.bridge, n));
        let (first, last) = (COMMON + 1, COMMON + displaced);
        let end = last + growth;
        let original = [(COMMON, kept.clone()), (first, dropped), (last, moved.clone())];
        let replacement = [(COMMON, kept), (first, moved), (end, added)];

        let old_tip = mine(&mut chain, 0, COMMON..=last, &original);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan_to(old_tip).await?;
        let new_tip = mine(&mut source.lock().unwrap(), 7, first..=end, &replacement);

        let (original, replacement) = (recorded(&original), recorded(&replacement));
        assert_eq!(fixture.payments("deposits").await?, original);
        Ok(Self { fixture, new_tip, original, replacement })
    }

    async fn assert_replaced(&self) -> anyhow::Result<()> {
        self.fixture.recover().await?;
        self.fixture.scan_to(self.new_tip).await?;
        assert_eq!(self.fixture.payments("deposits").await?, self.replacement);
        // The payment in the common block was never displaced.
        assert_eq!(self.fixture.payments("archived_deposits").await?, self.original[1..]);
        Ok(())
    }
}

/// Mines `heights` on one branch, with each payment at its listed height.
fn mine(
    chain: &mut Chain,
    fork: u32,
    heights: RangeInclusive<u32>,
    payments: &[(u32, Transaction)],
) -> BitcoinBlock {
    let tip = *heights.end();
    for height in heights {
        let mined = payments.iter().filter(|(at, _)| *at == height);
        chain.block(height, fork, mined.map(|(_, tx)| tx.clone()).collect());
    }
    chain.checkpoint(tip).block
}

fn recorded(payments: &[(u32, Transaction)]) -> Vec<(i64, String)> {
    payments.iter().map(|(at, tx)| (i64::from(*at), tx.compute_txid().to_string())).collect()
}

#[tokio::test]
async fn a_fork_of_100_saved_blocks_is_replaced() -> anyhow::Result<()> {
    Fork::new(100, 0).await?.assert_replaced().await
}

#[tokio::test]
async fn a_fork_of_101_saved_blocks_keeps_the_original() -> anyhow::Result<()> {
    let fixture = Fork::new(101, 0).await?.fixture;
    let original = fixture.deposits().await?;
    fixture.assert_kept(&original, "exceeds the history repair limit").await
}

#[tokio::test]
async fn blocks_added_by_a_longer_branch_do_not_count_as_displaced() -> anyhow::Result<()> {
    Fork::new(3, 120).await?.assert_replaced().await
}

/// The first fork replaces one block, but its approval at 2 depends on it and is scanned again.
#[tokio::test]
async fn a_second_fork_during_the_scan_counts_against_the_same_limit() -> anyhow::Result<()> {
    for (first, refused) in [(2, true), (3, false)] {
        let (fixture, source) = Fixture::late_proposal(102).await?;
        fixture.scan(&[102]).await?;
        let (old, original) = (fixture.position().await?.block, fixture.deposits().await?);
        let shallow = remine_proposal(&mut source.lock().unwrap(), old, 1);
        let server = reply_to(source, "getblockheader", json!(shallow), move |chain, req| {
            let reply = chain.answer(req);
            for height in first..102 {
                chain.block(height, 2, vec![]);
            }
            remine_proposal(chain, old, 2);
            reply
        })?;
        let result = fixture.poll_at(&server.url("deeper")).await;
        if refused {
            assert_error(result, "exceeds the history repair limit");
            assert_eq!(fixture.position().await?.block, old);
            assert_eq!(fixture.deposits().await?, original);
        } else {
            result?;
            assert!(fixture.deposits().await?.is_empty());
        }
    }
    Ok(())
}
