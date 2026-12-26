use std::sync::Arc;

use anyhow::Context as _;
use tokio::{sync::watch::Receiver, time::interval};

use via_btc_client::client::{reorg_window_start, BitcoinClient, DetectorWindow, HeaderUpdate};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, WatchPositions, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Verifier, VerifierDal,
};
use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
use zksync_types::btc_block::ReplacedBlock;

use crate::metrics::{ReorgInfo, METRICS};

mod metrics;

#[cfg(test)]
mod tests;

#[derive(Debug)]
enum ReorgKind {
    Soft,
    Hard,
}

// Adapt Graph Node's early reorg outcome and Chainlink's metrics-after-success ordering.
// Via defers reorg metrics until the outer commit because the transaction can still roll back.
// https://github.com/graphprotocol/graph-node/blob/6838f4e3cf3607c5bc32ef705dd05aec1eb057ab/chain/ethereum/src/polling_block_stream.rs#L181-L186
// https://github.com/smartcontractkit/chainlink-evm/blob/ea52d84d2f7aecf8b3dfb9cc88db1ab6e6cd6ba2/pkg/logpoller/observability.go#L60-L66
#[derive(Debug)]
struct DetectedReorg {
    kind: ReorgKind,
    start_block: i64,
    end_block: i64,
}

#[derive(Debug)]
pub struct ViaVerifierReorgDetector {
    config: ViaReorgDetectorConfig,
    pool: ConnectionPool<Verifier>,
    btc_client: Arc<BitcoinClient>,
    headers: DetectorWindow,
}

impl ViaVerifierReorgDetector {
    pub fn new(
        config: ViaReorgDetectorConfig,
        pool: ConnectionPool<Verifier>,
        btc_client: Arc<BitcoinClient>,
    ) -> Self {
        Self { config, pool, btc_client, headers: DetectorWindow::default() }
    }

    pub async fn run(mut self, mut stop_receiver: Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = interval(self.config.poll_interval());
        METRICS.reorg_data[&ReorgInfo::StartBlock].set(0);
        METRICS.reorg_data[&ReorgInfo::EndBlock].set(0);
        METRICS.soft_reorg.inc_by(0);
        METRICS.hard_reorg.inc_by(0);

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = self.pool.connection_tagged("via_verifier_reorg_detector").await?;
            if let Err(err) = self.loop_iteration(&mut storage).await {
                METRICS.errors.inc();
                tracing::error!("Reorg detector failed to fetch new blocks: {err:#}");
                drop(storage);
                ViaIndexerDal::retry_displacement(&self.pool, err, timer.period(), stop_receiver.changed()).await?;
            }
        }

        tracing::info!("Stop signal received, via_verifier_reorg_detector is shutting down");
        Ok(())
    }

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<()> {
        let transaction = BTC_WATCH_OWNER.begin(storage).await?;
        let reorg = self.process_chain(transaction).await?;
        if let Some(reorg) = reorg {
            METRICS.reorg_data[&ReorgInfo::StartBlock].set(reorg.start_block as usize);
            METRICS.reorg_data[&ReorgInfo::EndBlock].set(reorg.end_block as usize);
            match reorg.kind {
                ReorgKind::Soft => METRICS.soft_reorg.inc(),
                ReorgKind::Hard => METRICS.hard_reorg.inc(),
            };
        }
        Ok(())
    }

    async fn process_chain(
        &mut self,
        mut storage: Connection<'_, Verifier>,
    ) -> anyhow::Result<Option<DetectedReorg>> {
        if let Some((height, batch)) = storage.via_l1_block_dal().has_reorg_in_progress().await? {
            // A reader may have committed the marker, or the detector may have restarted.
            METRICS.reorg_data[&ReorgInfo::StartBlock].set(height as usize);
            tracing::debug!(height, batch, "Reorg in progress. Waiting for external recovery");
            return Ok(None);
        }

        let positions = storage.via_indexer_dal().watch_positions().await?;
        // An empty store starts at the lower position to leave no header gap before the higher one.
        let seed = positions.map(|saved| saved.proof);
        let Some(height) = storage.via_indexer_dal().get_or_seed_detector_tip(seed).await? else {
            return Ok(None);
        };
        let saved: Vec<_> = positions.into_iter().flat_map(WatchPositions::iter).collect();
        let window = self.config.reorg_window();
        let first = reorg_window_start(height, window);
        let rows = storage.via_l1_block_dal().list_l1_blocks(first, window).await?;
        let update = self
            .headers
            .check(&self.btc_client, &self.config, first..=height, &rows, saved.iter().copied())
            .await;
        match update {
            Err(err) => {
                let replaced = err.downcast::<ReplacedBlock>()?;
                ViaIndexerDal::commit_displacement(storage, replaced.0).await?;
                tracing::error!("{replaced}");
                let start_block = i64::from(replaced.0.height);
                Ok(Some(DetectedReorg {
                    kind: ReorgKind::Hard,
                    start_block,
                    end_block: height.max(start_block),
                }))
            }
            Ok(HeaderUpdate::Append(blocks)) => {
                for (number, hash) in blocks {
                    storage.via_l1_block_dal().insert_l1_block(number, hash.to_string()).await?;
                }
                storage.commit().await?;
                Ok(None)
            }
            Ok(HeaderUpdate::ReplacedFrom { height: start, displaced }) => {
                let affects_saved = saved.iter().any(|s| start <= i64::from(s.through().height));
                let result =
                    Self::record_reorg(storage, start, height, affects_saved).await.map(Some);
                match displaced {
                    Some(block) => result.context(ReplacedBlock(block)),
                    None => result,
                }
            }
        }
    }

    async fn record_reorg(
        mut storage: Connection<'_, Verifier>,
        start_block: i64,
        end_block: i64,
        affects_saved: bool,
    ) -> anyhow::Result<DetectedReorg> {
        // Publish the marker under the same gate as the last withdrawal admission check.
        storage.via_indexer_dal().lock_withdrawal_invalidation().await?;
        let keep = start_block - 1;
        let deposit =
            storage.via_transactions_dal().get_l1_batch_number_affected_by_reorg(keep).await?;
        let source =
            storage.via_votes_dal().get_l1_batch_number_affected_by_source_reorg(keep).await?;
        let affected = deposit.into_iter().chain(source).min();
        let pending = storage.via_transactions_dal().get_not_finalized_transactions(keep).await?;
        let batch = affected.unwrap_or_default();
        storage.via_l1_block_dal().insert_reorg_metadata(start_block, batch).await?;
        storage.commit().await?;
        let kind = if !affects_saved && affected.is_none() && pending == 0 {
            tracing::info!("Soft reorg detected: no transactions affected");
            ReorgKind::Soft
        } else {
            tracing::warn!(batch, pending, affects_saved, "Bitcoin reorg requires reconciliation");
            ReorgKind::Hard
        };
        Ok(DetectedReorg { kind, start_block, end_block })
    }
}

#[cfg(test)]
mod position_tests {
    use std::{sync::Mutex, time::Duration};

    use bitcoin::{hashes::Hash, BlockHash};
    use via_test_utils::{
        bitcoin_chain::{regtest_client, Chain},
        bitcoin_rpc::BitcoinRpcServer,
    };
    use via_verifier_block_reverter::ViaVerifierBlockReverter;
    use via_verifier_dal::via_indexer_dal::PAYMENT_MODULE;
    use zksync_types::btc_block::{BitcoinBlock, ScanCheckpoint};

    use super::*;

    struct Fixture {
        chain: Arc<Mutex<Chain>>,
        client: Arc<BitcoinClient>,
        pool: ConnectionPool<Verifier>,
        storage: Connection<'static, Verifier>,
        _server: BitcoinRpcServer,
    }

    impl Fixture {
        async fn new(chain: Chain, stored: u32, saved: WatchPositions) -> anyhow::Result<Self> {
            let pool = ConnectionPool::<Verifier>::test_pool().await;
            let mut storage = pool.connection().await?;
            for height in 1..=stored {
                let hash = chain.canonical[&height].to_string();
                storage.via_l1_block_dal().insert_l1_block(height.into(), hash).await?;
            }
            let mut dal = storage.via_indexer_dal();
            dal.init_checkpoint("via_btc_watch", saved.proof).await?;
            dal.init_checkpoint(PAYMENT_MODULE, saved.payments.unwrap()).await?;
            let chain = Arc::new(Mutex::new(chain));
            let source = chain.clone();
            let server = BitcoinRpcServer::new(None, false, move |_, request| {
                source.lock().unwrap().answer(&request)
            })?;
            let client = regtest_client(&server.url("positions"));
            Ok(Self { chain, client, pool, storage, _server: server })
        }

        fn replace_from(&self, fork: u32) {
            let mut chain = self.chain.lock().unwrap();
            let tip = *chain.canonical.keys().max().unwrap();
            for height in fork..=tip {
                chain.block(height, 1, vec![]);
            }
        }

        // Skip the polling loop because other tests compare its process-wide metrics.
        async fn detect(&mut self) -> anyhow::Result<Option<DetectedReorg>> {
            let mut detector = ViaVerifierReorgDetector::new(
                ViaReorgDetectorConfig::for_tests(),
                self.pool.clone(),
                self.client.clone(),
            );
            let owner = BTC_WATCH_OWNER.begin(&mut self.storage).await?;
            detector.process_chain(owner).await
        }
    }

    fn chain(tip: u32) -> Chain {
        let mut chain = Chain::default();
        for height in 1..=tip {
            chain.block(height, 0, vec![]);
        }
        chain
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fork_below_the_window_stops_at_the_lowest_replaced_position() -> anyhow::Result<()> {
        // The detector compares 51 to 150, so its rows cover neither position.
        for (fork, lost) in [(None, None), (Some(15), Some(20)), (Some(5), Some(10))] {
            let chain = chain(150);
            let saved = WatchPositions {
                proof: chain.checkpoint(10),
                payments: Some(chain.checkpoint(20)),
            };
            let mut fixture = Fixture::new(chain, 150, saved).await?;
            if let Some(fork) = fork {
                fixture.replace_from(fork);
            }
            let found = fixture.detect().await?;
            let found = found.map(|r| (matches!(r.kind, ReorgKind::Hard), r.start_block));
            assert_eq!(found, lost.map(|height| (true, height)));
            let mut storage = fixture.storage;
            let marker = storage.via_l1_block_dal().has_reorg_in_progress().await?;
            assert_eq!(marker, lost.map(|height| (height, 0)));
            assert_eq!(storage.via_indexer_dal().watch_positions().await?, Some(saved));
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn payment_dependency_above_the_new_headers_is_checked() -> anyhow::Result<()> {
        // The first append ends at 52. Bitcoin contradicts the proposal at 200 and lacks block 201.
        for (height, replaced) in [(200, true), (201, false)] {
            let chain = chain(200);
            let required = BitcoinBlock { height, hash: BlockHash::all_zeros() };
            let payments = ScanCheckpoint { required: Some(required), ..chain.checkpoint(2) };
            let saved = WatchPositions { proof: chain.checkpoint(1), payments: Some(payments) };
            let mut fixture = Fixture::new(chain, 0, saved).await?;
            match fixture.detect().await {
                Ok(found) => {
                    assert_eq!(found.map(|r| r.start_block), replaced.then_some(200));
                    assert!(replaced, "A shorter chain authorized new headers");
                }
                Err(error) => assert!(!replaced && !error.is::<ReplacedBlock>(), "{error:#}"),
            }
            let mut storage = fixture.storage;
            let marker = storage.via_l1_block_dal().has_reorg_in_progress().await?;
            assert_eq!(marker, replaced.then_some((200, 0)));
            let tip = storage.via_l1_block_dal().get_last_l1_block().await?;
            assert_eq!(tip.map(|(height, _)| height), replaced.then_some(1));
            assert_eq!(storage.via_indexer_dal().watch_positions().await?, Some(saved));
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cleanup_requires_the_payment_position_to_remain_active() -> anyhow::Result<()> {
        for (required, lost) in [(None, None), (None, Some(3)), (Some(4), Some(4))] {
            let chain = chain(6);
            let payments = ScanCheckpoint {
                required: required.map(|height| chain.checkpoint(height).block),
                ..chain.checkpoint(3)
            };
            let saved = WatchPositions { proof: chain.checkpoint(1), payments: Some(payments) };
            let fixture = Fixture::new(chain, 6, saved).await?;
            fixture.replace_from(lost.unwrap_or(6));
            let mut storage = fixture.storage;
            storage.via_l1_block_dal().insert_reorg_metadata(6, 0).await?;

            let (stop, receiver) = tokio::sync::watch::channel(false);
            let config = ViaReorgDetectorConfig { poll_interval_ms: 1 };
            let reverter = ViaVerifierBlockReverter::new(fixture.pool, config, fixture.client);
            let task = tokio::spawn(reverter.run(receiver));
            tokio::time::timeout(Duration::from_secs(10), async {
                while storage.via_l1_block_dal().has_reorg_in_progress().await? == Some((6, 0)) {
                    tokio::task::yield_now().await;
                }
                stop.send(true)?;
                task.await?
            })
            .await??;

            let marker = storage.via_l1_block_dal().has_reorg_in_progress().await?;
            assert_eq!(marker, lost.map(|height| (i64::from(height), 0)));
            let tip = storage.via_l1_block_dal().get_last_l1_block().await?;
            assert_eq!(tip.map(|(height, _)| height), Some(if lost.is_some() { 6 } else { 5 }));
            assert_eq!(storage.via_indexer_dal().watch_positions().await?, Some(saved));
        }
        Ok(())
    }
}
