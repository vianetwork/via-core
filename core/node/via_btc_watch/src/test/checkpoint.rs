use std::{
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

use bitcoin::{hashes::Hash, Address, BlockHash, Transaction, Txid};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;
use via_btc_client::{client::BitcoinClient, indexer::BitcoinInscriptionIndexer};
use via_main_node_reorg_detector::ViaMainNodeReorgDetector;
use via_test_utils::{bitcoin_chain, bitcoin_rpc::BitcoinRpcServer};
use zksync_config::{configs::via_reorg_detector::ViaReorgDetectorConfig, ViaBtcWatchConfig};
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_types::{
    protocol_version::ProtocolSemanticVersion,
    via_wallet::{SystemWallets, SystemWalletsDetails},
    ProtocolVersion, ProtocolVersionId,
};

use crate::BtcWatch;

type FetchBarrier = (String, oneshot::Sender<()>, mpsc::Receiver<()>);

#[derive(Default)]
struct Chain {
    base: bitcoin_chain::Chain,
    requests: Vec<Value>,
    barrier: Option<FetchBarrier>,
}

struct FetchPause {
    entered: oneshot::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Drop for FetchPause {
    fn drop(&mut self) {
        let _ = self.release.send(());
    }
}

struct BitcoinFixture {
    chain: Arc<Mutex<Chain>>,
    server: BitcoinRpcServer,
    wallets: SystemWallets,
}

impl BitcoinFixture {
    fn new() -> anyhow::Result<Self> {
        let chain = Arc::new(Mutex::new(Chain::default()));
        let server = {
            let chain = chain.clone();
            BitcoinRpcServer::new(Some(Duration::from_secs(10)), true, move |actor, mut request| {
                request["actor"] = json!(actor);
                let (result, barrier) = {
                    let mut chain = chain.lock().unwrap();
                    chain.requests.push(request.clone());
                    let result = chain.base.answer(&request);
                    let barrier = if chain.barrier.as_ref().is_some_and(|(hash, _, _)| {
                        (matches!(request["method"].as_str(), Some("getblock" | "getrawtransaction"))
                            && request["params"][0] == *hash)
                            || (request["method"] == "getblockhash" && result == *hash)
                    }) {
                        chain.barrier.take()
                    } else {
                        None
                    };
                    (result, barrier)
                };
                if let Some((_, entered, release)) = barrier {
                    let _ = entered.send(());
                    release.recv_timeout(Duration::from_secs(45)).unwrap();
                }
                result
            })?
        };
        Ok(Self { chain, server, wallets: bitcoin_chain::fixture_wallets() })
    }

    fn client(&self, actor: &str) -> Arc<BitcoinClient> {
        bitcoin_chain::regtest_client(&self.server.url(actor))
    }

    fn block(&self, height: u32, fork: u32, txdata: Vec<Transaction>) -> BlockHash {
        self.chain.lock().unwrap().base.block(height, fork, txdata)
    }

    fn deposit(&self) -> Transaction {
        bitcoin_chain::deposit(&self.wallets.bridge)
    }

    fn upgrade(&self, version: ProtocolSemanticVersion) -> (Transaction, Transaction) {
        self.chain.lock().unwrap().base.protocol_upgrade(&self.wallets.governance, version)
    }

    fn governance_update(&self) -> (Transaction, Address) {
        let address = bitcoin_chain::p2wpkh(2);
        (
            self.chain.lock().unwrap().base.governance_update(&self.wallets.governance, &address),
            address,
        )
    }

    fn bootstrap_config(&self) -> zksync_config::configs::via_consensus::ViaGenesisConfig {
        self.chain.lock().unwrap().base.bootstrap(&self.wallets)
    }

    fn pause(&self, hash: impl ToString) -> FetchPause {
        let (entered, receiver) = oneshot::channel();
        let (release, blocked) = mpsc::channel();
        self.chain.lock().unwrap().barrier = Some((hash.to_string(), entered, blocked));
        FetchPause { entered: receiver, release }
    }

    async fn seed(&self, pool: &ConnectionPool<Core>) -> anyhow::Result<()> {
        let mut storage = pool.connection().await?;
        let saved = self.chain.lock().unwrap().base.checkpoint(1);
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        storage
            .via_indexer_dal()
            .insert_wallets(&SystemWalletsDetails::try_from(self.wallets.clone())?, 1)
            .await?;
        let version = ProtocolVersion {
            version: ProtocolSemanticVersion {
                minor: ProtocolVersionId::Version27,
                ..ProtocolSemanticVersion::default()
            },
            ..ProtocolVersion::default()
        };
        storage.protocol_versions_dal().save_protocol_version_with_tx(&version).await?;
        let canonical = self.chain.lock().unwrap().base.canonical.clone();
        for (height, hash) in canonical {
            storage.via_l1_block_dal().insert_l1_block(i64::from(height), hash.to_string()).await?;
        }
        Ok(())
    }

    fn empty_blocks(tip: u32) -> anyhow::Result<Self> {
        let fixture = Self::new()?;
        for height in 1..=tip {
            fixture.block(height, 0, vec![]);
        }
        Ok(fixture)
    }

    async fn seeded_reader(
        &self,
        is_main_node: bool,
    ) -> anyhow::Result<(ConnectionPool<Core>, Connection<'static, Core>, BtcWatch)> {
        let pool = ConnectionPool::<Core>::test_pool().await;
        self.seed(&pool).await?;
        let reader = self.reader_for_role(pool.clone(), is_main_node).await?;
        Ok((pool.clone(), pool.connection().await?, reader))
    }

    async fn deposit_ahead_of_checkpoint(
        &self,
    ) -> anyhow::Result<(ConnectionPool<Core>, Connection<'static, Core>, BtcWatch)> {
        self.block(2, 0, vec![self.deposit()]);
        let (pool, mut storage, mut reader) = self.seeded_reader(false).await?;
        let saved = storage.via_indexer_dal().watch_checkpoint().await?;
        reader.loop_iteration(&mut storage).await?;
        storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", saved, &Default::default())
            .await?;
        Ok((pool, storage, reader))
    }

    async fn assert_scan_blocked(
        &self,
        reader: &mut BtcWatch,
        storage: &mut Connection<'_, Core>,
    ) -> anyhow::Result<()> {
        let requests = self.chain.lock().unwrap().requests.len();
        reader.loop_iteration(storage).await?;
        assert_eq!(self.chain.lock().unwrap().requests.len(), requests);
        Ok(())
    }

    async fn reader(&self, pool: ConnectionPool<Core>) -> anyhow::Result<BtcWatch> {
        self.reader_for_role(pool, true).await
    }

    async fn reader_for_role(
        &self,
        pool: ConnectionPool<Core>,
        is_main_node: bool,
    ) -> anyhow::Result<BtcWatch> {
        let client = self.client("reader");
        BtcWatch::new(
            ViaBtcWatchConfig::for_tests(),
            BitcoinInscriptionIndexer::new(client, Arc::new(self.wallets.clone())),
            pool,
            is_main_node,
        )
        .await
    }

    fn start_detector(
        &self,
        pool: &ConnectionPool<Core>,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<anyhow::Result<()>>) {
        let (stop, receiver) = watch::channel(false);
        let detector = ViaMainNodeReorgDetector::new(
            ViaReorgDetectorConfig { poll_interval_ms: 60_000 },
            pool.clone(),
            self.client("detector"),
        );
        (stop, tokio::spawn(detector.run(receiver)))
    }

    async fn detect_until(&self, pool: &ConnectionPool<Core>, query: &str) -> anyhow::Result<()> {
        let (stop, detector) = self.start_detector(pool);
        let result = wait_until(pool, query).await;
        stop.send(true)?;
        detector.await??;
        result
    }

    async fn sync_headers(&self, pool: &ConnectionPool<Core>) -> anyhow::Result<()> {
        let hash = self.chain.lock().unwrap().base.canonical[&3];
        self.detect_until(pool, &format!("SELECT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number=3 AND hash='{hash}')"))
            .await
    }
}

async fn wait_until(pool: &ConnectionPool<Core>, query: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut storage = pool.connection().await?;
        while !sqlx::query_scalar::<_, bool>(query).fetch_one(storage.conn()).await? {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

async fn assert_deposit(
    storage: &mut Connection<'_, Core>,
    txid: Txid,
    expected_progress: u32,
) -> anyhow::Result<()> {
    let mut normalized = txid.to_byte_array();
    normalized.reverse();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT l1_block_number, l1_tx_mint::text FROM transactions WHERE signature=$1")
            .bind(normalized.as_slice())
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(rows, vec![(2, "500000000000000".into())]);
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, expected_progress);
    Ok(())
}

const OWNER_WAITER: &str = "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=1464095563::oid AND objid=0 AND objsubid=2 AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))";
const SOFT_RECOVERED: &str = "SELECT NOT EXISTS(SELECT 1 FROM via_l1_reorg) AND EXISTS(SELECT 1 FROM via_indexer_metadata WHERE module='via_btc_watch' AND last_indexer_l1_block=1) AND NOT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number>1)";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detector_keeps_a_replaced_successor_even_if_the_tip_returns() -> anyhow::Result<()> {
    // A reply for 2 can replace 3 directly. A reply for 1 can also contradict the parent named by 3.
    for common in [1, 2] {
        let mut original = bitcoin_chain::Chain::default();
        let mut other = bitcoin_chain::Chain::default();
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut db = pool.connection().await?;
        for height in 1..=5 {
            let hash = original.block(height, 0, vec![]);
            other.block(height, u32::from(height > common), vec![]);
            if height <= common + 2 {
                db.via_l1_block_dal().insert_l1_block(height.into(), hash.to_string()).await?;
            }
        }
        let saved = original.checkpoint(3);
        db.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        let parent = json!(original.canonical[&common]);
        let server = BitcoinRpcServer::new(None, false, move |_, request| {
            if request["method"] == "getblockheader" && request["params"][0] == parent {
                other.answer(&request)
            } else {
                original.answer(&request)
            }
        })?;
        let detector = ViaMainNodeReorgDetector::new(
            ViaReorgDetectorConfig { poll_interval_ms: 60_000 },
            pool.clone(),
            bitcoin_chain::regtest_client(&server.url("detector")),
        );
        let (stop, receiver) = watch::channel(false);
        let task = tokio::spawn(detector.run(receiver));
        wait_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg) OR EXISTS(SELECT 1 FROM via_l1_blocks WHERE number = 5)").await?;
        stop.send(true)?;
        task.await??;
        assert_eq!(db.via_l1_block_dal().has_reorg_in_progress().await?, Some((3, 0)));
        assert!(db.via_l1_block_dal().list_l1_blocks(5, 1).await?.is_empty());
        assert_eq!(db.via_indexer_dal().watch_checkpoint().await?, saved);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_detector_keeps_the_saved_block_when_bitcoin_replaces_it() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let saved = fixture.chain.lock().unwrap().base.checkpoint(1);
    fixture.block(1, 1, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    let mut storage = pool.connection().await?;
    storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
    fixture.detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_blocks)").await?;
    assert_eq!(
        storage.via_l1_block_dal().get_last_l1_block().await?,
        Some((1, saved.block.hash.to_string()))
    );
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    fixture.block(1, 0, vec![]);
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_branch_scan_rolls_back_before_unread_headers_are_replaced() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    let old = fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut pause = fixture.pause(old);
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move {
        let result = reader.loop_iteration(&mut scan_pool.connection().await?).await;
        Ok::<_, anyhow::Error>((reader, result))
    });
    (&mut pause.entered).await?;
    let deposit = fixture.deposit();
    fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    let (stop, detector) = fixture.start_detector(&pool);
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(pool.connection().await?.via_l1_block_dal().has_reorg_in_progress().await?, None);
    drop(pause);
    let (mut reader, result) = scan.await??;
    assert!(result.unwrap_err().to_string().contains("Bitcoin parent changed"));
    wait_until(&pool, SOFT_RECOVERED).await?;
    stop.send(true)?;
    detector.await??;
    fixture.sync_headers(&pool).await?;
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detection_owns_unchanged_progress_before_reader_fetches() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(3)?;
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let deposit = fixture.deposit();
    let replacement = fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    let mut pause = fixture.pause(replacement);
    let (stop, detector) = fixture.start_detector(&pool);
    let wait_timeout = Duration::from_secs(10);
    timeout(wait_timeout, &mut pause.entered).await.expect("block hash barrier timed out")?;
    let requests =
        fixture.chain.lock().unwrap().requests.iter().filter(|request| request["actor"] == "/reader").count();
    let mut reader = fixture.reader(pool.clone()).await?;
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move {
        reader.loop_iteration(&mut scan_pool.connection().await?).await?;
        Ok::<_, anyhow::Error>(reader)
    });
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(
        fixture.chain.lock().unwrap().requests.iter().filter(|request| request["actor"] == "/reader").count(),
        requests
    );
    drop(pause);
    wait_until(&pool, SOFT_RECOVERED).await?;
    stop.send(true)?;
    timeout(wait_timeout, detector).await.expect("detector shutdown timed out")??;
    let mut reader = timeout(wait_timeout, scan).await.expect("reader scan timed out")??;
    timeout(wait_timeout, fixture.sync_headers(&pool)).await.expect("header sync timed out")?;
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_proves_the_last_retained_header_at_the_rollback_limit() -> anyhow::Result<()> {
    for depth in [100, 101] {
        let fixture = BitcoinFixture::empty_blocks(102)?;
        let (pool, mut storage, _) = fixture.seeded_reader(true).await?;
        let saved = storage.via_indexer_dal().watch_checkpoint().await?;
        // A detector looking at the last 100 headers sees the same first mismatch in both cases.
        storage.via_l1_block_dal().insert_reorg_metadata(3, 0).await?;
        for height in 103 - depth..=102 {
            fixture.block(height, 1, vec![]);
        }
        let mut pause = fixture.pause(saved.block.hash);
        let (stop, detector) = fixture.start_detector(&pool);
        timeout(Duration::from_secs(10), &mut pause.entered).await??;
        stop.send(true)?;
        drop(pause);
        timeout(Duration::from_secs(10), detector).await???;
        let pending = storage.via_l1_block_dal().has_reorg_in_progress().await?;
        assert_eq!(pending, (depth > 100).then_some((3, 0)));
        let tip = storage.via_l1_block_dal().get_last_l1_block().await?.unwrap();
        assert_eq!(tip.0, if depth == 100 { 2 } else { 102 });
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_soft_marker_blocks_scans_and_resumes_after_restart() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(3)?;
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let deposit = fixture.deposit();
    fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    sqlx::raw_sql("CREATE FUNCTION interrupt_soft_recovery() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'soft recovery interrupted'; END $$; CREATE TRIGGER interrupt_soft_recovery BEFORE DELETE ON via_l1_reorg FOR EACH ROW EXECUTE FUNCTION interrupt_soft_recovery();")
        .execute(storage.conn()).await?;
    fixture
        .detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg WHERE l1_block_number=2 AND l1_batch_number=0)")
        .await?;
    fixture.assert_scan_blocked(&mut reader, &mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    sqlx::raw_sql("DROP TRIGGER interrupt_soft_recovery ON via_l1_reorg; DROP FUNCTION interrupt_soft_recovery();")
        .execute(storage.conn())
        .await?;
    fixture.detect_until(&pool, SOFT_RECOVERED).await?;
    fixture.sync_headers(&pool).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hard_detection_commits_pending_state_and_blocks_reader() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    fixture.block(2, 0, vec![fixture.deposit()]);
    fixture.block(3, 0, vec![]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    reader.loop_iteration(&mut storage).await?;
    sqlx::query("UPDATE transactions SET l1_batch_number=3 WHERE is_priority").execute(storage.conn()).await?;
    fixture.block(2, 100, vec![]);
    fixture.block(3, 100, vec![]);
    fixture
        .detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg WHERE l1_block_number=2 AND l1_batch_number=3)")
        .await?;
    fixture.assert_scan_blocked(&mut reader, &mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 3)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_execution_ahead_of_the_watch_blocks_header_cleanup() -> anyhow::Result<()> {
    for (pending, batch, height, mismatch) in [
        (false, Some(3_i64), 2, 2),
        (false, None, 2, 2),
        (true, Some(3), 2, 2),
        (true, None, 0, 2),
        (true, None, 2, 3),
    ] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let (pool, mut storage, _) = fixture.deposit_ahead_of_checkpoint().await?;
        let first = fixture.chain.lock().unwrap().base.checkpoint(1);
        if mismatch == 3 {
            // The first mismatching header can follow a gap containing an executed deposit.
            let old = fixture.block(3, 0, vec![]);
            storage.via_l1_block_dal().delete_l1_blocks(1).await?;
            storage.via_l1_block_dal().insert_l1_block(3, old.to_string()).await?;
        }
        if pending {
            storage.via_l1_block_dal().insert_reorg_metadata(mismatch, 0).await?;
        }

        // L2 sync can finish during detection or while cleanup rechecks the saved Bitcoin block.
        let replacement = fixture.block(2, 1, vec![]);
        if mismatch == 3 {
            fixture.block(3, 1, vec![]);
        }
        let mut pause = fixture.pause(if pending { first.block.hash } else { replacement });
        let (stop, task) = fixture.start_detector(&pool);
        timeout(Duration::from_secs(10), &mut pause.entered).await??;
        stop.send(true)?;
        sqlx::query("UPDATE transactions SET miniblock_number=8, l1_batch_number=$1, l1_block_number=$2 WHERE is_priority")
            .bind(batch)
            .bind(height)
            .execute(storage.conn())
            .await?;
        drop(pause);
        task.await??;

        let expected = if pending { 0 } else { batch.unwrap_or(0) };
        assert_eq!(
            storage.via_l1_block_dal().has_reorg_in_progress().await?,
            Some((mismatch, expected))
        );
        let last = storage.via_l1_block_dal().get_last_l1_block().await?;
        assert_eq!(last.map(|(height, _)| height), Some(mismatch));
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, first);
        let row: (Option<i64>, i32) = sqlx::query_as(
            "SELECT l1_batch_number, l1_block_number FROM transactions WHERE is_priority AND miniblock_number=8"
        ).fetch_one(storage.conn()).await?;
        assert_eq!(row, (batch, height));
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_keeps_the_stop_when_startup_resets_an_unsealed_deposit() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (pool, mut storage, mut reader) = fixture.deposit_ahead_of_checkpoint().await?;
    let saved = fixture.chain.lock().unwrap().base.checkpoint(1);
    // Older external nodes could save the execution before the block header or the Bitcoin scan.
    sqlx::query("UPDATE transactions SET miniblock_number = 8 WHERE is_priority")
        .execute(storage.conn())
        .await?;
    storage.via_l1_block_dal().insert_reorg_metadata(2, 0).await?;
    let header = storage.via_l1_block_dal().get_last_l1_block().await?;
    assert_eq!(header.as_ref().map(|(height, _)| *height), Some(2));

    // Let the detector read the marker but hold its deletion until the startup reset commits.
    let mut startup = storage.start_transaction().await?;
    sqlx::query("LOCK TABLE via_l1_reorg IN SHARE MODE").execute(startup.conn()).await?;
    let (stop, detector) = fixture.start_detector(&pool);
    wait_until(
        &pool,
        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation = 'via_l1_reorg'::regclass
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
            AND NOT granted)",
    )
    .await?;
    stop.send(true)?;
    startup.transactions_dal().reset_transactions_state(zksync_types::L2BlockNumber(7)).await?;
    startup.commit().await?;
    timeout(Duration::from_secs(10), detector).await???;

    let pending: bool = sqlx::query_scalar(
        "SELECT miniblock_number IS NULL AND l1_batch_number IS NULL FROM transactions WHERE is_priority",
    )
    .fetch_one(storage.conn())
    .await?;
    assert!(pending);
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 0)));
    assert_eq!(storage.via_l1_block_dal().get_last_l1_block().await?, header);
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    fixture.assert_scan_blocked(&mut reader, &mut storage).await
}

#[tokio::test]
async fn restart_refuses_reader_effects_ahead_of_the_saved_block() -> anyhow::Result<()> {
    for rotation in [false, true] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let effect = if rotation { fixture.governance_update().0 } else { fixture.deposit() };
        fixture.block(2, 0, vec![effect]);
        let (pool, mut storage, mut reader) = fixture.seeded_reader(!rotation).await?;
        let saved = storage.via_indexer_dal().watch_checkpoint().await?;
        reader.loop_iteration(&mut storage).await?;
        let complete = storage.via_indexer_dal().watch_checkpoint().await?;
        storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", saved, &Default::default())
            .await?;
        let err = via_node_storage_init::initialize_storage(
            pool.clone(),
            fixture.client("restart"),
            None,
            ViaBtcWatchConfig::for_tests(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("does not cover"), "{err:#}");
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
        storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", complete, &Default::default())
            .await?;
        via_node_storage_init::initialize_storage(
            pool,
            fixture.client("reconciled"),
            None,
            ViaBtcWatchConfig::for_tests(),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn restart_retains_the_earliest_block_when_a_pending_fork_grows() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(3)?;
    let (pool, mut storage, _) = fixture.seeded_reader(true).await?;
    storage.via_l1_block_dal().insert_reorg_metadata(3, 0).await?;
    fixture.block(1, 1, vec![]);
    let error = via_node_storage_init::initialize_storage(
        pool,
        fixture.client("restart"),
        None,
        ViaBtcWatchConfig::for_tests(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("replaced"), "{error:#}");
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    Ok(())
}

async fn confirm_proof(storage: &mut Connection<'_, Core>, proof: Txid) -> anyhow::Result<()> {
    use zksync_types::{
        block::L1BatchHeader, btc_inscription_operations::ViaBtcInscriptionRequestType as Request,
        L1BatchNumber,
    };

    let batch = L1BatchNumber(1);
    let header = L1BatchHeader::new(batch, 100, Default::default(), ProtocolVersionId::Version27);
    storage.blocks_dal().insert_mock_l1_batch(&header).await?;
    for kind in [Request::CommitL1BatchOnchain, Request::CommitProofOnchain] {
        let id = storage
            .btc_sender_dal()
            .via_save_btc_inscriptions_request(batch, kind.as_str().into(), vec![], 0)
            .await?;
        if matches!(kind, Request::CommitProofOnchain) {
            let history = storage
                .btc_sender_dal()
                .insert_inscription_request_history(&[1; 32], &proof[..], id, &[], &[], 0, 1)
                .await?;
            storage.btc_sender_dal().confirm_inscription(id, history).await?;
        }
        storage.via_blocks_dal().insert_l1_batch_inscription_request_id(batch, id, kind).await?;
    }
    Ok(())
}

fn vote_fixture() -> anyhow::Result<(BitcoinFixture, Transaction)> {
    use zksync_types::H256;

    let fixture = BitcoinFixture::empty_blocks(1)?;
    let proof = bitcoin_chain::batch_proof(
        &mut fixture.chain.lock().unwrap().base,
        1,
        H256::repeat_byte(1),
        H256::zero(),
        2,
    );
    let txid = proof.compute_txid();
    fixture.block(2, 0, vec![bitcoin_chain::vote_for(txid)]);
    Ok((fixture, proof))
}

#[tokio::test]
async fn vote_eligibility_is_checked_after_lookup_and_survives_restart() -> anyhow::Result<()> {
    for during_lookup in [true, false] {
        let (fixture, proof) = vote_fixture()?;
        let txid = proof.compute_txid();
        fixture.chain.lock().unwrap().base.transactions.insert(txid.to_string(), proof);
        let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
        if during_lookup {
            let mut pause = fixture.pause(txid);
            let (scan, confirm) = tokio::join!(reader.loop_iteration(&mut storage), async {
                timeout(Duration::from_secs(10), &mut pause.entered).await??;
                confirm_proof(&mut pool.connection().await?, txid).await?;
                drop(pause);
                Ok::<_, anyhow::Error>(())
            });
            confirm?;
            scan?;
        } else {
            reader.loop_iteration(&mut storage).await?;
            confirm_proof(&mut storage, txid).await?;
        }
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
        let expected = if during_lookup { (0, 1, 1) } else { (0, 0, 0) };
        assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, expected);
        fixture.block(3, 0, vec![]);
        fixture.sync_headers(&pool).await?;
        let mut restarted = fixture.reader(pool).await?;
        restarted.loop_iteration(&mut storage).await?;
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
        assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_vote_proof_retries_only_for_a_confirmed_reference() -> anyhow::Result<()> {
    let (fixture, proof) = vote_fixture()?;
    let txid = proof.compute_txid();
    let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    confirm_proof(&mut storage, txid).await?;
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains(&format!("Reading proof {txid}")), "{error:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 0, 0));

    fixture.chain.lock().unwrap().base.transactions.insert(txid.to_string(), proof);
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
    assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 1, 1));
    Ok(())
}

#[tokio::test]
async fn unknown_or_invalid_vote_references_do_not_block_progress() -> anyhow::Result<()> {
    use zksync_types::H256;

    let mut chain = bitcoin_chain::Chain::default();
    let proof =
        bitcoin_chain::batch_proof(&mut chain, 2, H256::repeat_byte(2), H256::repeat_byte(1), 2);
    let batch = chain.transactions.values().next().unwrap();
    // Neither a batch in place of a proof nor a proof for batch 2 can authorize a vote for batch 1.
    for reference in [None, Some(batch), Some(&proof)] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let txid = reference.map_or_else(Txid::all_zeros, Transaction::compute_txid);
        fixture.block(2, 0, vec![bitcoin_chain::vote_for(txid)]);
        let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
        if let Some(transaction) = reference {
            confirm_proof(&mut storage, txid).await?;
            let mut store = fixture.chain.lock().unwrap();
            store.base.transactions.clone_from(&chain.transactions);
            store.base.transactions.insert(txid.to_string(), transaction.clone());
        }
        reader.loop_iteration(&mut storage).await?;
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
        assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 0, 0));
        assert_eq!(storage.via_votes_dal().get_vote_count(2).await?, (0, 0, 0));
    }
    Ok(())
}

#[tokio::test]
async fn replay_skips_the_saved_deposit_and_queues_the_new_one() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let first = fixture.deposit();
    let mut second = fixture.deposit();
    second.input[0].previous_output.vout = 2;
    fixture.block(2, 0, vec![first.clone(), second.clone()]);
    let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let parser = via_btc_client::indexer::MessageParser::new(bitcoin::Network::Regtest);
    let known = parser.parse_bridge_transaction(&first, 2, 0, &fixture.wallets);
    let known = [known.as_slice(), known.as_slice()].concat();
    assert_eq!(crate::message_processors::enqueue_deposits(&mut storage, &known).await?, 1);
    assert_eq!(crate::message_processors::enqueue_deposits(&mut storage, &known).await?, 0);
    reader.loop_iteration(&mut storage).await?;
    let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT priority_op_id, hash FROM transactions WHERE is_priority ORDER BY priority_op_id",
    )
    .fetch_all(storage.conn())
    .await?;
    assert_eq!(rows.len(), 2);
    for (index, tx) in [first, second].iter().enumerate() {
        assert_deposit(&mut storage, tx.compute_txid(), 2).await?;
        let messages = parser.parse_bridge_transaction(tx, 2, index, &fixture.wallets);
        let [via_btc_client::types::FullInscriptionMessage::L1ToL2Message(msg)] = &messages[..]
        else {
            anyhow::bail!("Expected one deposit");
        };
        let expected = zksync_types::l1::via_l1::ViaL1Deposit::try_from(msg)?.l1_tx().unwrap();
        assert_eq!(rows[index].0, expected.serial_id().0 as i64);
        assert_eq!(rows[index].1, expected.hash().as_bytes());
    }
    Ok(())
}

#[tokio::test]
async fn reapproval_restores_both_wallet_roles_under_the_new_approval() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let next = via_test_utils::utils::test_wallets();
    fixture.block(1, 0, vec![]);
    let approval = fixture.chain.lock().unwrap().base.reapprove_bridge(&fixture.wallets, &next);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut storage = pool.connection().await?;
    for (height, expected) in [(2, &next), (3, &fixture.wallets), (4, &next)] {
        let mut reader = fixture.reader(pool.clone()).await?;
        reader.loop_iteration(&mut storage).await?;
        let roles = storage.via_indexer_dal().get_system_wallets_raw(height).await?.unwrap();
        let actual = SystemWallets::try_from(roles)?;
        assert_eq!(actual.bridge, expected.bridge);
        assert_eq!(actual.verifiers, expected.verifiers);
    }
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT tx_hash FROM via_wallets WHERE l1_block_number = 4")
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(ids, vec![approval.to_string(); 2]);
    Ok(())
}

async fn assert_uncredited_retry(
    db: &mut Connection<'_, Core>,
    error: anyhow::Error,
) -> anyhow::Result<()> {
    assert!(!error.is::<zksync_types::btc_block::ReplacedBlock>(), "{error:#}");
    assert_eq!(db.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert!(db.via_l1_block_dal().has_reorg_in_progress().await?.is_none());
    let count = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions WHERE is_priority")
        .fetch_one(db.conn())
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn losing_confirmation_depth_rolls_back_the_payment_until_catch_up() -> anyhow::Result<()> {
    for main in [true, false] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let payment = fixture.deposit();
        let paid = fixture.block(2, 0, vec![payment.clone()]);
        let tip = fixture.block(3, 0, vec![]);
        let (_, mut db, mut reader) = fixture.seeded_reader(main).await?;
        reader.btc_watch_config.block_confirmations = 1;
        let mut pause = fixture.pause(paid);
        let (scan, shortened) = tokio::join!(reader.loop_iteration(&mut db), async {
            (&mut pause.entered).await?;
            fixture.chain.lock().unwrap().base.canonical.remove(&3);
            drop(pause);
            Ok::<_, anyhow::Error>(())
        });
        shortened?;
        assert_uncredited_retry(&mut db, scan.unwrap_err()).await?;
        fixture.chain.lock().unwrap().base.canonical.insert(3, tip);
        reader.loop_iteration(&mut db).await?;
        assert_deposit(&mut db, payment.compute_txid(), 2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn stale_detector_rows_cannot_become_a_saved_proposal_dependency() -> anyhow::Result<()> {
    for (late, sparse, stale) in
        [(3, false, true), (4, false, true), (4, true, false), (4, true, true)]
    {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &fixture.wallets.governance,
            &via_test_utils::utils::test_wallets().bridge,
            &fixture.wallets.verifiers,
        );
        let deposit = fixture.deposit();
        fixture.block(2, 0, vec![approval, deposit.clone()]);
        fixture.block(3, 0, vec![]);
        if sparse {
            // The local table has 3 and 5 but no row for the proposal at 4.
            fixture.block(4, 0, vec![proposal.clone()]);
            fixture.block(5, 0, vec![]);
            fixture.chain.lock().unwrap().base.canonical.remove(&4);
        }
        let (pool, mut db, mut reader) = fixture.seeded_reader(late == 3 || !stale).await?;
        let fork = u32::from(stale);
        fixture.block(3, fork, vec![]);
        let hash = fixture.block(late, fork, vec![proposal]);
        if sparse {
            fixture.block(5, fork, vec![]);
        }
        let result = reader.loop_iteration(&mut db).await;
        if stale {
            assert_uncredited_retry(&mut db, result.unwrap_err()).await?;
            // Only unread headers belong to the old branch. Recovery can discard them and retry.
            fixture
                .detect_until(
                    &pool,
                    "SELECT NOT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number=3)",
                )
                .await?;
            fixture.sync_headers(&pool).await?;
            reader.loop_iteration(&mut db).await?;
        } else {
            result?;
        }
        let saved = db.via_indexer_dal().watch_checkpoint().await?;
        assert_eq!(
            saved.required,
            Some(zksync_types::btc_block::BitcoinBlock { height: late, hash })
        );
        assert_deposit(&mut db, deposit.compute_txid(), 2).await?;
        if sparse {
            fixture.block(6, fork, vec![]);
            fixture
                .detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number=6)")
                .await?;
            via_node_storage_init::initialize_storage(
                pool,
                fixture.client("restart"),
                None,
                ViaBtcWatchConfig::for_tests(),
            )
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn both_node_roles_retry_approval_before_switching_deposits() -> anyhow::Result<()> {
    for is_main_node in [true, false] {
        let fixture = BitcoinFixture::new()?;
        let old = &fixture.wallets;
        let next = via_test_utils::utils::test_wallets().bridge;
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &old.governance,
            &next,
            &old.verifiers,
        );
        let id = proposal.compute_txid().to_string();
        let before = fixture.deposit();
        let mut after = bitcoin_chain::deposit(&next);
        after.lock_time = bitcoin::absolute::LockTime::from_consensus(3);
        let expected =
            [(2, before.compute_txid().to_string()), (3, after.compute_txid().to_string())];
        let mut stale = fixture.deposit();
        stale.lock_time = after.lock_time;
        fixture.block(1, 0, vec![]);
        fixture.block(
            2,
            0,
            vec![approval, bitcoin_chain::deposit(&next), before, proposal.clone()],
        );
        fixture.block(3, 0, vec![stale, after]);
        let pool = ConnectionPool::<Core>::test_pool().await;
        fixture.seed(&pool).await?;
        let mut reader = fixture.reader_for_role(pool.clone(), is_main_node).await?;
        let mut storage = pool.connection().await?;
        let mut observer = pool.connection().await?;
        fixture.chain.lock().unwrap().base.transactions.remove(&id);
        for (height, count, bridge) in [(1, 0, &old.bridge), (2, 1, &next), (3, 2, &next)] {
            let result = reader.loop_iteration(&mut storage).await;
            if height == 1 {
                assert!(result.unwrap_err().to_string().contains("Cannot verify bridge proposal"));
                fixture
                    .chain
                    .lock()
                    .unwrap()
                    .base
                    .transactions
                    .insert(id.clone(), proposal.clone());
            } else {
                result?;
            }
            assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, height);
            let rows = observer.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
            assert_eq!(&SystemWallets::try_from(rows)?.bridge, bridge);
            let deposits: Vec<(i32, String)> = sqlx::query_as(
                "SELECT l1_block_number, encode(signature,'hex') FROM transactions WHERE is_priority ORDER BY l1_block_number",
            ).fetch_all(observer.conn()).await?;
            assert_eq!(deposits, expected[..count]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_missed_fork_stops_both_roles_before_crediting_the_replacement_payment(
) -> anyhow::Result<()> {
    for main in [true, false] {
        let fixture = BitcoinFixture::new()?;
        let old = &fixture.wallets;
        let next = via_test_utils::utils::test_wallets();
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &old.governance,
            &next.bridge,
            &next.verifiers,
        );
        fixture.block(1, 0, vec![]);
        let original = fixture.block(2, 0, vec![proposal.clone(), approval.clone()]);
        fixture.block(3, 0, vec![]);
        let (pool, mut storage, mut reader) = fixture.seeded_reader(main).await?;
        reader.loop_iteration(&mut storage).await?;
        let saved = storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?.unwrap();
        assert_eq!((saved.block.height, saved.block.hash), (2, original));
        let rows = storage.via_indexer_dal().get_system_wallets_raw(2).await?.unwrap();
        assert_eq!(SystemWallets::try_from(rows.clone())?.bridge, next.bridge);

        // Only the reader sees the switch. On the replacement branch the proposal is too late.
        fixture.block(2, 100, vec![approval]);
        fixture.block(
            3,
            100,
            vec![proposal, fixture.deposit(), bitcoin_chain::deposit(&next.bridge)],
        );
        let error = reader.loop_iteration(&mut storage).await.unwrap_err();
        assert!(error.to_string().contains("replaced"), "{error}");
        let mut restarted = fixture.reader_for_role(pool.clone(), main).await?;
        restarted.loop_iteration(&mut storage).await?;
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            via_node_storage_init::initialize_storage(
                pool.clone(),
                fixture.client("restart"),
                None,
                ViaBtcWatchConfig::for_tests(),
            ),
        )
        .await?
        .unwrap_err();
        assert!(error.to_string().contains("Saved work"));
        assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 0)));
        assert_eq!(storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?, Some(saved));
        assert_eq!(storage.via_indexer_dal().get_system_wallets_raw(2).await?, Some(rows));
        let credits: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM transactions WHERE is_priority")
                .fetch_one(storage.conn())
                .await?;
        assert_eq!(credits, 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_missing_header_at_a_rotation_is_filled_with_the_scan() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (handover, next) = fixture.governance_update();
    let header = fixture.block(2, 0, vec![handover]);
    fixture.block(3, 0, vec![]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    sqlx::query("DELETE FROM via_l1_blocks WHERE number=2").execute(storage.conn()).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_l1_block_dal().list_l1_blocks(2, 1).await?, [(2, header.to_string())]);
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
    fixture.reader(pool).await?.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    assert_eq!(storage.via_indexer_dal().wallets_at(3).await?.governance, next);
    Ok(())
}

#[tokio::test]
async fn retired_governance_cannot_hold_progress_with_an_unmined_proposal() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let (handover, next) = fixture.governance_update();
    let (_, stale) = fixture.chain.lock().unwrap().base.bridge_update(
        &fixture.wallets.governance,
        &bitcoin_chain::p2wpkh(3),
        &fixture.wallets.verifiers,
    );
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![handover]);
    fixture.block(3, 0, vec![stale]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut storage = pool.connection().await?;
    for height in [2, 3] {
        fixture.reader(pool.clone()).await?.loop_iteration(&mut storage).await?;
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, height);
    }
    let saved = storage.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(
        SystemWallets::try_from(saved)?,
        SystemWallets { governance: next, ..fixture.wallets }
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_stop_commit_retries_the_observed_replacement_after_a_switch_back(
) -> anyhow::Result<()> {
    for startup in [false, true] {
        check_stop_retry(startup).await?;
    }
    Ok(())
}

async fn check_stop_retry(startup: bool) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (pool, mut storage, reader) = fixture.seeded_reader(true).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    fixture.block(1, 1, vec![]);
    // The sequence exposes the attempted commit even though the trigger rolls it back.
    sqlx::raw_sql(
        "CREATE SEQUENCE stop_attempts;
         CREATE FUNCTION reject_first_stop() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('stop_attempts') = 1 THEN
                 PERFORM pg_advisory_xact_lock(761);
                 RAISE EXCEPTION 'first stop refused';
             END IF;
             RETURN NEW;
         END $$;
         CREATE CONSTRAINT TRIGGER reject_stop AFTER INSERT ON via_l1_reorg
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_first_stop()",
    )
    .execute(storage.conn())
    .await?;
    let mut barrier = storage.start_transaction().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(761)").execute(barrier.conn()).await?;
    let (stop, receiver) = watch::channel(false);
    let run = if startup {
        let client = fixture.client("startup");
        let pool = pool.clone();
        tokio::spawn(async move {
            let err = via_node_storage_init::initialize_storage(
                pool,
                client,
                None,
                ViaBtcWatchConfig::for_tests(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.downcast::<zksync_types::btc_block::ReplacedBlock>()?.0, saved.block);
            Ok(())
        })
    } else {
        tokio::spawn(reader.run(receiver))
    };
    wait_until(&pool, "SELECT is_called FROM stop_attempts").await?;
    assert_eq!(fixture.block(1, 0, vec![]), saved.block.hash);
    let requests = fixture.chain.lock().unwrap().requests.len();
    barrier.commit().await?;
    wait_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg)").await?;
    if !startup {
        stop.send(true)?;
    }
    timeout(Duration::from_secs(5), run).await???;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inflight_sender_stop_blocks_the_reader_even_after_bitcoin_switches_back(
) -> anyhow::Result<()> {
    use via_btc_client::traits::BitcoinOps;
    use zksync_dal::via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER};

    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    fixture.block(1, 1, vec![]);
    let result = fixture.client("sender").verified_tip(saved).await;
    let mut read_only = storage.start_transaction().await?;
    sqlx::query("SET TRANSACTION READ ONLY").execute(read_only.conn()).await?;
    let failure = read_only.via_indexer_dal().retain_displacement(result).await.unwrap_err();
    assert!(failure.is::<zksync_dal::DalError>());
    read_only.rollback().await?;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, None);
    fixture.block(1, 0, vec![]);
    let requests = fixture.chain.lock().unwrap().requests.len();
    let owner = BTC_WATCH_OWNER.begin(&mut storage).await?;
    let period = Duration::from_millis(10);
    let blocked = ViaIndexerDal::retry_displacement(&pool, failure, period, std::future::ready(()));
    let pending = timeout(Duration::from_secs(2), blocked).await?.unwrap_err();
    owner.commit().await?;
    let retry =
        ViaIndexerDal::retry_displacement(&pool, pending, period, std::future::pending::<()>());
    timeout(Duration::from_secs(5), retry).await??;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    fixture.assert_scan_blocked(&mut reader, &mut storage).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upgrade_waits_for_inclusion_and_a_late_proposal_needs_another_approval(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let first = ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into());
    let patch = ProtocolSemanticVersion::new(first.minor, 1.into());
    let (proposal, approval) = fixture.upgrade(patch);
    let gov = &fixture.wallets.governance;
    let boundary = fixture.chain.lock().unwrap().base.governance_update(gov, gov);
    fixture.block(2, 0, vec![fixture.deposit(), approval, boundary]);
    let (pool, mut storage, mut watcher) = fixture.seeded_reader(true).await?;
    let err = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(format!("{err:#}").contains("no block inclusion"), "{err:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions")
            .fetch_one(storage.conn())
            .await?,
        0
    );

    // The external node follows main-node versions and has no local upgrade decision to make.
    let (_external, mut replica, mut sync) = fixture.seeded_reader(false).await?;
    sync.loop_iteration(&mut replica).await?;
    assert_eq!(replica.via_indexer_dal().watch_checkpoint().await?.block.height, 2);

    let inclusion = fixture.block(3, 0, vec![proposal.clone()]);
    storage.via_l1_block_dal().insert_l1_block(3, inclusion.to_string()).await?;
    let mut restarted = fixture.reader_for_role(pool.clone(), true).await?;
    restarted.loop_iteration(&mut storage).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    assert_eq!(saved.block.height, 2);
    assert_eq!(saved.through().hash, inclusion);
    assert_eq!(storage.protocol_versions_dal().latest_semantic_version().await?, Some(first));
    restarted.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);

    let again = fixture.chain.lock().unwrap().base.approve_upgrade(gov, &proposal);
    let approved = fixture.block(4, 0, vec![again]);
    storage.via_l1_block_dal().insert_l1_block(4, approved.to_string()).await?;
    let error = restarted.loop_iteration(&mut storage).await.unwrap_err();
    assert!(format!("{error:#}").contains("patch upgrade"), "{error:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_approval_pauses_the_whole_scan_without_losing_the_registered_version(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let current = ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into());
    let patch = ProtocolSemanticVersion::new(current.minor, 1.into());
    let (proposal, approval) = fixture.upgrade(patch);
    fixture.block(2, 0, vec![fixture.deposit(), approval, proposal]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    for _ in 0..2 {
        let err = reader.loop_iteration(&mut storage).await.unwrap_err();
        assert!(format!("{err:#}").contains("patch upgrade"), "{err:#}");
        assert_eq!(storage.protocol_versions_dal().latest_semantic_version().await?, Some(current));
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions")
                .fetch_one(storage.conn())
                .await?,
            0
        );
        reader = fixture.reader_for_role(pool.clone(), true).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_commit_rolls_back_deposit_wallet_and_upgrade_then_same_reader_retries(
) -> anyhow::Result<()> {
    use crate::metrics::{InscriptionStage, METRICS};

    let gauge = &METRICS.inscriptions_processed[&InscriptionStage::Upgrade];
    let before = gauge.get();
    let fixture = BitcoinFixture::new()?;
    let deposit = fixture.deposit();
    let (proposal, upgrade) =
        fixture.upgrade(ProtocolSemanticVersion::new(ProtocolVersionId::Version28, 0.into()));
    let (wallet_update, new_governance) = fixture.governance_update();
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![deposit.clone(), wallet_update, proposal, upgrade]);
    fixture.block(3, 0, vec![]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    sqlx::raw_sql("CREATE FUNCTION reject_watch_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'watch commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_watch_commit AFTER UPDATE ON via_indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_watch_commit();")
        .execute(storage.conn()).await?;
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("watch commit rejected"), "{error}");
    assert_eq!(gauge.get(), before);
    let mut observer = pool.connection().await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM transactions), (SELECT count(*) FROM via_wallets WHERE l1_block_number=2)",
    )
    .fetch_one(observer.conn())
    .await?;
    assert_eq!(counts, (0, 0));
    assert_eq!(
        observer.protocol_versions_dal().latest_semantic_version().await?.unwrap().minor,
        ProtocolVersionId::Version27
    );
    assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    sqlx::raw_sql("DROP TRIGGER reject_watch_commit ON via_indexer_metadata; DROP FUNCTION reject_watch_commit();")
        .execute(observer.conn())
        .await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(gauge.get(), 28);
    assert_deposit(&mut observer, deposit.compute_txid(), 2).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut observer, deposit.compute_txid(), 3).await?;
    assert_eq!(
        observer.protocol_versions_dal().latest_semantic_version().await?.unwrap().minor,
        ProtocolVersionId::Version28
    );
    let upgrade_hash: Option<Vec<u8>> = sqlx::query_scalar("SELECT upgrade_tx_hash FROM protocol_versions WHERE id=28")
        .fetch_one(observer.conn())
        .await?;
    let system_count: i64 = sqlx::query_scalar("SELECT count(*) FROM transactions WHERE hash=$1")
        .bind(upgrade_hash.unwrap())
        .fetch_one(observer.conn())
        .await?;
    assert_eq!(system_count, 1);
    let wallets = observer.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?.governance, new_governance);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initialization_seed_and_configured_restart_wait_for_owner() -> anyhow::Result<()> {
    use via_node_storage_init::initialize_storage;
    let fixture = BitcoinFixture::new()?;
    let bootstrap = fixture.bootstrap_config();
    let second = fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    let mut storage = pool.connection().await?;
    assert!(storage.via_indexer_dal().lock_btc_watch().await.is_err());
    let mut owner = storage.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    let mut other = pool.connection().await?;
    let mut verifier = other.start_transaction().await?;
    for query in [
        "SELECT pg_try_advisory_xact_lock(1464095562::bigint)",
        "SELECT pg_try_advisory_xact_lock(1464095559::bigint)",
        "SELECT pg_try_advisory_xact_lock(1464095561,0)",
    ] {
        assert!(sqlx::query_scalar::<_, bool>(query).fetch_one(verifier.conn()).await?);
    }
    verifier.commit().await?;
    let init = tokio::spawn(initialize_storage(
        pool.clone(),
        fixture.client("initializer"),
        Some(bootstrap.clone()),
        ViaBtcWatchConfig::for_tests(),
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), 0);
    owner.rollback().await?;
    init.await??;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    let wallets = storage.via_indexer_dal().get_system_wallets_raw(1).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?, fixture.wallets);
    let mut owner = storage.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    let (stop, detector) = fixture.start_detector(&pool);
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(other.via_l1_block_dal().get_last_l1_block().await?, None);
    assert!(!fixture.chain.lock().unwrap().requests.iter().any(|request| request["actor"] == "/detector"));
    owner.rollback().await?;
    wait_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number=3)").await?;
    stop.send(true)?;
    detector.await??;
    let first_hash = fixture.chain.lock().unwrap().base.canonical[&1];
    assert_eq!(
        storage.via_l1_block_dal().list_l1_blocks(1, 1).await?,
        [(1, first_hash.to_string())]
    );
    let mut reader = fixture.reader_for_role(pool.clone(), false).await?;
    let mut pause = fixture.pause(second);
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move { reader.loop_iteration(&mut scan_pool.connection().await?).await });
    (&mut pause.entered).await?;
    let restart = tokio::spawn(initialize_storage(
        pool.clone(),
        fixture.client("initializer"),
        Some(bootstrap),
        ViaBtcWatchConfig { restart_indexing: true, ..ViaBtcWatchConfig::for_tests() },
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    drop(pause);
    scan.await??;
    assert!(restart.await?.unwrap_err().to_string().contains("Cannot move Bitcoin checkpoint"));
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    Ok(())
}
