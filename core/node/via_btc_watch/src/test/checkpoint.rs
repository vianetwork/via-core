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
use via_test_utils::{
    bitcoin_chain::{self, inscription, packed_version},
    bitcoin_rpc::BitcoinRpcServer,
};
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
                        (request["method"] == "getblock" && request["params"][0] == *hash)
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

    fn upgrade(&self) -> Transaction {
        let proposal = inscription(
            b"SystemContractUpgradeProposal",
            vec![packed_version(ProtocolVersionId::Version28), vec![2; 32], vec![3; 32], vec![4; 32]],
        );
        let mut payload = b"VIA_PROTOCOL:UPGRADE\0".to_vec();
        payload.extend(proposal.compute_txid().to_byte_array());
        let mut chain = self.chain.lock().unwrap();
        chain.base.transactions.insert(proposal.compute_txid().to_string(), proposal);
        chain.base.approval(&self.wallets.governance, &payload)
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

    fn pause(&self, hash: BlockHash) -> FetchPause {
        let (entered, receiver) = oneshot::channel();
        let (release, blocked) = mpsc::channel();
        self.chain.lock().unwrap().barrier = Some((hash.to_string(), entered, blocked));
        FetchPause { entered: receiver, release }
    }

    async fn seed(&self, pool: &ConnectionPool<Core>) -> anyhow::Result<()> {
        let mut storage = pool.connection().await?;
        storage.via_indexer_dal().init_indexer_metadata("via_btc_watch", 1).await?;
        storage.via_wallet_dal().insert_wallets(&SystemWalletsDetails::try_from(self.wallets.clone())?, 0).await?;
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
            BitcoinInscriptionIndexer::new(client.clone(), Arc::new(self.wallets.clone())),
            client,
            pool,
            is_main_node,
        )
        .await
    }

    fn detector(&self, pool: ConnectionPool<Core>) -> ViaMainNodeReorgDetector {
        ViaMainNodeReorgDetector::new(
            ViaReorgDetectorConfig { poll_interval_ms: 60_000 },
            pool,
            self.client("detector"),
            true,
        )
    }

    async fn detect_until(&self, pool: &ConnectionPool<Core>, query: &str) -> anyhow::Result<()> {
        let (stop, receiver) = watch::channel(false);
        let detector = tokio::spawn(self.detector(pool.clone()).run(receiver));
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

async fn assert_deposit(storage: &mut Connection<'_, Core>, txid: Txid, expected_progress: u64) -> anyhow::Result<()> {
    let mut normalized = txid.to_byte_array();
    normalized.reverse();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT l1_block_number, l1_tx_mint::text FROM transactions WHERE signature=$1")
            .bind(normalized.as_slice())
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(rows, vec![(2, "500000000000000".into())]);
    assert_eq!(storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, expected_progress);
    Ok(())
}

const OWNER_WAITER: &str = "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=1464095563::oid AND objid=0 AND objsubid=2 AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))";
const SOFT_RECOVERED: &str = "SELECT NOT EXISTS(SELECT 1 FROM via_l1_reorg) AND EXISTS(SELECT 1 FROM via_indexer_metadata WHERE module='via_btc_watch' AND last_indexer_l1_block=1) AND NOT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number>1)";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scan_finishes_before_soft_recovery_and_replacement_deposit_is_imported() -> anyhow::Result<()> {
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
        reader.loop_iteration(&mut scan_pool.connection().await?).await?;
        Ok::<_, anyhow::Error>(reader)
    });
    (&mut pause.entered).await?;
    let deposit = fixture.deposit();
    fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    let (stop, receiver) = watch::channel(false);
    let detector = tokio::spawn(fixture.detector(pool.clone()).run(receiver));
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(pool.connection().await?.via_l1_block_dal().has_reorg_in_progress().await?, None);
    drop(pause);
    let mut reader = scan.await??;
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
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let deposit = fixture.deposit();
    let replacement = fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    let mut pause = fixture.pause(replacement);
    let (stop, receiver) = watch::channel(false);
    let detector = tokio::spawn(fixture.detector(pool.clone()).run(receiver));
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
async fn committed_soft_marker_blocks_scans_and_resumes_after_restart() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await?;
    let deposit = fixture.deposit();
    fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    sqlx::raw_sql("CREATE FUNCTION interrupt_soft_recovery() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'soft recovery interrupted'; END $$; CREATE TRIGGER interrupt_soft_recovery BEFORE DELETE ON via_l1_reorg FOR EACH ROW EXECUTE FUNCTION interrupt_soft_recovery();")
        .execute(storage.conn()).await?;
    fixture
        .detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg WHERE l1_block_number=2 AND l1_batch_number=0)")
        .await?;
    let requests = fixture.chain.lock().unwrap().requests.len();
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    assert_eq!(storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, 3);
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
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![fixture.deposit()]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut storage = pool.connection().await?;
    reader.loop_iteration(&mut storage).await?;
    sqlx::query("UPDATE transactions SET l1_batch_number=3 WHERE is_priority").execute(storage.conn()).await?;
    fixture.block(2, 100, vec![]);
    fixture.block(3, 100, vec![]);
    fixture
        .detect_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg WHERE l1_block_number=2 AND l1_batch_number=3)")
        .await?;
    let requests = fixture.chain.lock().unwrap().requests.len();
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    assert_eq!(storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, 3);
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 3)));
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
            assert_eq!(
                observer.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?,
                height
            );
            let rows = observer.via_wallet_dal().get_system_wallets_raw(3).await?.unwrap();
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
        assert_eq!(
            storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?,
            height
        );
    }
    let saved = storage.via_wallet_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(
        SystemWallets::try_from(saved)?,
        SystemWallets { governance: next, ..fixture.wallets }
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_commit_rolls_back_deposit_wallet_and_upgrade_then_same_reader_retries() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let deposit = fixture.deposit();
    let upgrade = fixture.upgrade();
    let (wallet_update, new_governance) = fixture.governance_update();
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![deposit.clone(), wallet_update, upgrade]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut storage = pool.connection().await?;
    sqlx::raw_sql("CREATE FUNCTION reject_watch_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'watch commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_watch_commit AFTER UPDATE ON via_indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_watch_commit();")
        .execute(storage.conn()).await?;
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("watch commit rejected"), "{error}");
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
    assert_eq!(observer.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, 1);
    sqlx::raw_sql("DROP TRIGGER reject_watch_commit ON via_indexer_metadata; DROP FUNCTION reject_watch_commit();")
        .execute(observer.conn())
        .await?;
    reader.loop_iteration(&mut storage).await?;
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
    let wallets = observer.via_wallet_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?.governance, new_governance);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initialization_seed_and_configured_restart_wait_for_owner() -> anyhow::Result<()> {
    use via_node_storage_init::ViaMainNodeStorageInitializer;
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    let second = fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    let bootstrap = fixture.bootstrap_config();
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
    let init = tokio::spawn(ViaMainNodeStorageInitializer::new(
        pool.clone(),
        fixture.client("initializer"),
        bootstrap.clone(),
        ViaBtcWatchConfig::for_tests(),
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), 0);
    owner.rollback().await?;
    init.await??;
    assert_eq!(storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, 1);
    let wallets = storage.via_wallet_dal().get_system_wallets_raw(1).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?, fixture.wallets);
    let mut owner = storage.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    let (stop, receiver) = watch::channel(false);
    let detector = tokio::spawn(fixture.detector(pool.clone()).run(receiver));
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(other.via_l1_block_dal().get_last_l1_block().await?, None);
    assert!(!fixture.chain.lock().unwrap().requests.iter().any(|request| request["actor"] == "/detector"));
    owner.rollback().await?;
    wait_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_blocks WHERE number=3)").await?;
    stop.send(true)?;
    detector.await??;
    let first_hash = fixture.chain.lock().unwrap().base.canonical[&1];
    assert_eq!(storage.via_l1_block_dal().get_l1_block_hash(1).await?, Some(first_hash.to_string()));
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut pause = fixture.pause(second);
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move { reader.loop_iteration(&mut scan_pool.connection().await?).await });
    (&mut pause.entered).await?;
    let restart = tokio::spawn(ViaMainNodeStorageInitializer::new(
        pool.clone(),
        fixture.client("initializer"),
        bootstrap,
        ViaBtcWatchConfig { restart_indexing: true, ..ViaBtcWatchConfig::for_tests() },
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    drop(pause);
    scan.await??;
    restart.await??;
    assert_eq!(storage.via_indexer_dal().get_last_processed_l1_block("via_btc_watch").await?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soft_recovery_preserves_zero_and_missing_progress() -> anyhow::Result<()> {
    for missing in [false, true] {
        let fixture = BitcoinFixture::new()?;
        let first = fixture.block(1, 0, vec![]);
        let boundary = fixture.block(2, 0, vec![]);
        fixture.block(3, 0, vec![]);
        let pool = ConnectionPool::<Core>::test_pool().await;
        fixture.seed(&pool).await?;
        let mut storage = pool.connection().await?;
        if missing {
            sqlx::query("DELETE FROM via_indexer_metadata WHERE module='via_btc_watch'")
                .execute(storage.conn())
                .await?;
        } else {
            storage.via_indexer_dal().update_last_processed_l1_block("via_btc_watch", 0).await?;
        }
        storage.via_l1_block_dal().insert_reorg_metadata(3, 0).await?;
        fixture.detect_until(&pool, "SELECT NOT EXISTS(SELECT 1 FROM via_l1_reorg)").await?;
        let progress: Option<i64> =
            sqlx::query_scalar("SELECT last_indexer_l1_block FROM via_indexer_metadata WHERE module='via_btc_watch'")
                .fetch_optional(storage.conn())
                .await?;
        assert_eq!(progress, if missing { None } else { Some(0) });
        assert_eq!(
            storage.via_l1_block_dal().list_l1_blocks(0, 10).await?,
            vec![(1, first.to_string()), (2, boundary.to_string())]
        );
    }
    Ok(())
}
