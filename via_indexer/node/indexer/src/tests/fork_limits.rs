use std::ops::RangeInclusive;

use super::*;

/// Both branches contain this block and its payment.
const COMMON: u32 = 2;

impl Fixture {
    /// Poll until `tip` is saved, however many blocks one poll reads.
    async fn scan_to(&self, tip: BitcoinBlock) -> anyhow::Result<()> {
        let mut reader = reader(&self.pool, &self.server.url("catch-up"));
        for _ in 0..10 {
            reader.loop_iteration(self.pool.connection().await?).await?;
            if self.saved_block().await? == tip {
                return Ok(());
            }
        }
        anyhow::bail!("History did not reach Bitcoin block {}", tip.height)
    }

    pub(super) async fn saved_block(&self) -> anyhow::Result<BitcoinBlock> {
        let mut storage = self.pool.connection().await?;
        let (height, hash): (i64, String) = sqlx::query_as(
            "SELECT last_indexer_l1_block, last_indexer_l1_hash FROM indexer_metadata",
        )
        .fetch_one(storage.conn())
        .await?;
        Ok(BitcoinBlock { height: height.try_into()?, hash: hash.parse()? })
    }

    async fn payments(&self, table: &str) -> anyhow::Result<Vec<(i64, String)>> {
        let query =
            format!("SELECT block_number, encode(tx_id, 'hex') FROM {table} ORDER BY block_number");
        let mut storage = self.pool.connection().await?;
        Ok(sqlx::query_as(&query).fetch_all(storage.conn()).await?)
    }
}

/// Saved history after Bitcoin replaced its newest blocks.
struct Fork {
    fixture: Fixture,
    old_tip: BitcoinBlock,
    new_tip: BitcoinBlock,
    original: Vec<(i64, String)>,
    replacement: Vec<(i64, String)>,
}

impl Fork {
    /// Bitcoin replaces the last `displaced` saved blocks and ends `growth` blocks higher.
    async fn new(displaced: u32, growth: u32) -> anyhow::Result<Self> {
        let wallets = fixture_wallets();
        let [kept, dropped, moved, added] = [1, 2, 3, 4].map(|n| deposit(&wallets.bridge, n));
        let (first, last) = (COMMON + 1, COMMON + displaced);
        let end = last + growth;
        let original = [(COMMON, kept.clone()), (first, dropped), (last, moved.clone())];
        let replacement = [(COMMON, kept), (first, moved), (end, added)];

        let mut chain = Chain::default();
        let genesis = chain.bootstrap(&wallets);
        let old_tip = mine(&mut chain, 0, COMMON..=last, &original);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan_to(old_tip).await?;
        let new_tip = mine(&mut source.lock().unwrap(), 7, first..=end, &replacement);

        let (original, replacement) = (recorded(&original), recorded(&replacement));
        assert_eq!(fixture.payments("deposits").await?, original);
        Ok(Self { fixture, old_tip, new_tip, original, replacement })
    }

    async fn assert_replaced(&self) -> anyhow::Result<()> {
        self.fixture.recover().await?;
        self.fixture.scan_to(self.new_tip).await?;
        assert_eq!(self.fixture.payments("deposits").await?, self.replacement);
        // The payment in the common block was never displaced.
        assert_eq!(self.fixture.payments("archived_deposits").await?, self.original[1..]);
        Ok(())
    }

    async fn assert_refused(&self) -> anyhow::Result<()> {
        // A running reader meets the fork before any restart.
        // It may pause first and report the refusal later.
        let mut running = reader(&self.fixture.pool, &self.fixture.server.url("running"));
        let _ = running.loop_iteration(self.fixture.pool.connection().await?).await;
        // Another restart must not get past the refusal.
        for _ in 0..2 {
            assert!(self.fixture.recover().await.is_err());
            assert!(self.fixture.stopped().await?);
            assert_eq!(self.fixture.saved_block().await?, self.old_tip);
            assert_eq!(self.fixture.payments("deposits").await?, self.original);
        }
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
    Fork::new(101, 0).await?.assert_refused().await
}

#[tokio::test]
async fn blocks_added_by_a_longer_branch_do_not_count_as_displaced() -> anyhow::Result<()> {
    Fork::new(3, 120).await?.assert_replaced().await
}

#[tokio::test]
async fn a_missing_saved_parent_keeps_the_original() -> anyhow::Result<()> {
    // The previous test recovers from this fork when every saved block is present.
    let fork = Fork::new(3, 120).await?;
    let removed = sqlx::query("DELETE FROM history_blocks WHERE height = $1")
        .bind(i64::from(COMMON + 2))
        .execute(fork.fixture.pool.connection().await?.conn())
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    fork.assert_refused().await
}

#[tokio::test]
async fn a_gap_found_on_startup_also_leaves_a_durable_stop() -> anyhow::Result<()> {
    let fork = Fork::new(3, 0).await?;
    sqlx::query("DELETE FROM history_blocks WHERE height = 4")
        .execute(fork.fixture.pool.connection().await?.conn())
        .await?;
    assert!(fork.fixture.initializer(false).indexer_wallets().await.is_err());
    assert!(fork.fixture.stopped().await?);
    fork.assert_refused().await
}
