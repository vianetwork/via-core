use std::{sync::Mutex, time::Duration};

use bitcoin::{hashes::Hash, BlockHash};
use serde_json::Value;
use tokio::sync::watch;
use via_test_utils::{
    bitcoin_chain::{regtest_client, Chain},
    bitcoin_rpc::BitcoinRpcServer,
};
use via_verifier_block_reverter::ViaVerifierBlockReverter;
use zksync_types::btc_block::ScanCheckpoint;

use super::*;

static METRIC_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct BitcoinFixture {
    client: Arc<BitcoinClient>,
    blocks: [BlockHash; 3],
    orphan: BlockHash,
    requests: Arc<Mutex<Vec<Value>>>,
    _server: BitcoinRpcServer,
}

impl BitcoinFixture {
    fn new() -> anyhow::Result<Self> {
        let mut chain = Chain::default();
        let blocks = [1, 2, 3].map(|height| chain.block(height, 0, vec![]));
        let orphan = chain.block(2, 9, vec![]);
        chain.canonical.insert(2, blocks[1]);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = {
            let requests = requests.clone();
            BitcoinRpcServer::new(None, false, move |_, request| {
                requests.lock().unwrap().push(request.clone());
                chain.answer(&request)
            })?
        };
        let client = regtest_client(&server.url("detector"));
        Ok(Self { client, blocks, orphan, requests, _server: server })
    }

    fn detector(&self, pool: &ConnectionPool<Verifier>) -> ViaVerifierReorgDetector {
        ViaVerifierReorgDetector::new(
            ViaReorgDetectorConfig::for_tests(),
            pool.clone(),
            self.client.clone(),
        )
    }

    fn assert_hits(&self, hashes: usize, headers: usize) {
        let requests = self.requests.lock().unwrap();
        for (method, count) in [("getblockhash", hashes), ("getblockheader", headers)] {
            assert_eq!(
                requests.iter().filter(|req| req["method"] == method).count(),
                count,
                "{method}"
            );
        }
        assert_eq!(requests.len(), hashes + headers);
    }

    async fn seed(
        &self,
        storage: &mut Connection<'_, Verifier>,
        reorg: bool,
        hard: bool,
    ) -> anyhow::Result<()> {
        storage.via_l1_block_dal().insert_l1_block(1, self.blocks[0].to_string()).await?;
        let tip_hash = if reorg { self.orphan } else { self.blocks[1] };
        let saved = if hard {
            ScanCheckpoint::at(2, tip_hash)
        } else {
            ScanCheckpoint::at(1, self.blocks[0])
        };
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        storage.via_l1_block_dal().insert_l1_block(2, tip_hash.to_string()).await?;
        if hard {
            sqlx::query("INSERT INTO via_transactions(priority_id,tx_id,receiver,value,canonical_tx_hash,l1_block_number,l1_batch_number) VALUES(1,$1,'fixture',1,$1,2,3)")
                .bind(vec![1_u8; 32]).execute(storage.conn()).await?;
        }
        Ok(())
    }
}

fn metrics() -> (u64, u64, usize, usize) {
    (
        METRICS.soft_reorg.get(),
        METRICS.hard_reorg.get(),
        METRICS.reorg_data[&ReorgInfo::StartBlock].get(),
        METRICS.reorg_data[&ReorgInfo::EndBlock].get(),
    )
}

async fn iterate(
    detector: &mut ViaVerifierReorgDetector,
    storage: &mut Connection<'_, Verifier>,
) -> anyhow::Result<()> {
    // The iteration must finish before a reintroduced 30-second handoff wait could expire.
    tokio::time::timeout(Duration::from_secs(10), detector.loop_iteration(storage)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_detector_waits_for_the_watch_then_checks_only_its_saved_suffix() -> anyhow::Result<()>
{
    for first in [1, 2] {
        let fixture = BitcoinFixture::new()?;
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        let mut detector = fixture.detector(&pool);
        iterate(&mut detector, &mut storage).await?;
        fixture.assert_hits(0, 0);

        let mut saved = ScanCheckpoint::at(first, fixture.blocks[first as usize - 1]);
        saved.required = Some(ScanCheckpoint::at(3, fixture.blocks[2]).block);
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        iterate(&mut detector, &mut storage).await?;
        let expected: Vec<_> = (1..=3)
            .zip(fixture.blocks)
            .filter(|(height, _)| *height >= i64::from(first))
            .map(|(height, hash)| (height, hash.to_string()))
            .collect();
        assert_eq!(storage.via_l1_block_dal().list_l1_blocks(1, 4).await?, expected);
        fixture.assert_hits(0, 1 + usize::from(first == 1));

        fixture.requests.lock().unwrap().clear();
        iterate(&mut detector, &mut storage).await?;
        fixture.assert_hits(0, 1);
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    }
    Ok(())
}

#[tokio::test]
async fn first_header_sync_keeps_a_replaced_checkpoint_or_later_proposal() -> anyhow::Result<()> {
    let _guard = METRIC_TEST_LOCK.lock().await;
    let fixture = BitcoinFixture::new()?;
    for (height, tip) in [(1, None), (2, Some(2)), (2, Some(3)), (3, None), (2, Some(4))] {
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        let mut detector = fixture.detector(&pool);
        let mut saved = ScanCheckpoint::at(1, fixture.blocks[0]);
        if height == 1 {
            saved.block.hash = BlockHash::all_zeros();
        } else {
            saved.required = Some(ScanCheckpoint::at(height, BlockHash::all_zeros()).block);
        }
        if let Some(tip) = tip {
            // A missing fourth block cannot erase a confirmed replacement in the gap at height two.
            let tip_hash = if tip == 3 { fixture.blocks[2] } else { BlockHash::all_zeros() };
            storage.via_l1_block_dal().insert_l1_block(tip, tip_hash.to_string()).await?;
        }
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        let before = metrics();
        iterate(&mut detector, &mut storage).await?;
        let (soft, hard, start, end) = metrics();
        assert_eq!((soft, hard, start), (before.0, before.1 + 1, height as usize));
        assert!(end >= start);
        iterate(&mut fixture.detector(&pool), &mut storage).await?;
        assert_eq!(metrics(), (soft, hard, start, end));
        assert_eq!(
            storage.via_l1_block_dal().has_reorg_in_progress().await?,
            Some((i64::from(height), 0))
        );
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detected_reorg_commits_before_recovery_without_header_sync() -> anyhow::Result<()> {
    let _guard = METRIC_TEST_LOCK.lock().await;
    for hard in [false, true] {
        let fixture = BitcoinFixture::new()?;
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        let mut observer = pool.connection().await?;
        fixture.seed(&mut storage, true, hard).await?;
        let before = metrics();
        let mut detector = fixture.detector(&pool);
        iterate(&mut detector, &mut storage).await?;
        assert_eq!(observer.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, if hard { 3 } else { 0 })));
        let mut owner = observer.start_transaction().await?;
        owner.via_indexer_dal().lock_btc_watch().await?;
        owner.commit().await?;
        fixture.assert_hits(2, 1);
        assert_eq!(metrics(), (before.0 + u64::from(!hard), before.1 + u64::from(hard), 2, 2));

        if hard {
            assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
            continue;
        }
        let (stop, receiver) = watch::channel(false);
        let reverter = tokio::spawn(ViaVerifierBlockReverter::new(pool, ViaReorgDetectorConfig { poll_interval_ms: 1 }, fixture.client.clone()).run(receiver));
        tokio::time::timeout(Duration::from_secs(10), async {
            while observer.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
                tokio::task::yield_now().await;
            }
            stop.send(true)?;
            reverter.await?
        })
        .await??;
        assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
        assert_eq!(observer.via_l1_block_dal().get_last_l1_block().await?, Some((1, fixture.blocks[0].to_string())));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_outer_commit_does_not_publish_reorg_metrics() -> anyhow::Result<()> {
    let _guard = METRIC_TEST_LOCK.lock().await;
    for hard in [false, true] {
        let fixture = BitcoinFixture::new()?;
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        fixture.seed(&mut storage, true, hard).await?;
        sqlx::raw_sql("CREATE FUNCTION reject_reorg_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'reorg commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_reorg_commit AFTER INSERT ON via_l1_reorg DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_reorg_commit();")
            .execute(storage.conn()).await?;
        let before = metrics();
        let mut detector = fixture.detector(&pool);
        let error = iterate(&mut detector, &mut storage).await.unwrap_err();
        assert!(format!("{error:#}").contains("reorg commit rejected"));
        assert_eq!(error.is::<ReplacedBlock>(), hard);
        assert!(error.is::<via_verifier_dal::DalError>());
        assert_eq!(metrics(), before);
        let mut observer = pool.connection().await?;
        assert_eq!(observer.via_l1_block_dal().has_reorg_in_progress().await?, None);
        let mut owner = observer.start_transaction().await?;
        owner.via_indexer_dal().lock_btc_watch().await?;
        owner.commit().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn canonical_chain_syncs_and_pending_recovery_stops_polling() -> anyhow::Result<()> {
    let _guard = METRIC_TEST_LOCK.lock().await;
    let fixture = BitcoinFixture::new()?;
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    fixture.seed(&mut storage, false, false).await?;
    let before = metrics();
    let mut detector = fixture.detector(&pool);
    iterate(&mut detector, &mut storage).await?;
    assert_eq!(
        storage.via_l1_block_dal().get_last_l1_block().await?,
        Some((3, fixture.blocks[2].to_string()))
    );
    assert_eq!(metrics(), before);
    fixture.assert_hits(0, 1);

    // A different writer can refill the suffix between polls and leave the same tip.
    storage.via_l1_block_dal().delete_l1_blocks(1).await?;
    storage.via_l1_block_dal().insert_l1_block(2, fixture.orphan.to_string()).await?;
    storage.via_l1_block_dal().insert_l1_block(3, fixture.blocks[2].to_string()).await?;
    iterate(&mut detector, &mut storage).await?;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 0)));

    let pending = metrics();
    let requests = fixture.requests.lock().unwrap().len();
    iterate(&mut detector, &mut storage).await?;
    assert_eq!(fixture.requests.lock().unwrap().len(), requests);
    assert_eq!(metrics(), pending);
    Ok(())
}
