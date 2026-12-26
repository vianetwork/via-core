use std::sync::Arc;

use anyhow::Context as _;
use tokio::{sync::watch::Receiver, time::interval};

use via_btc_client::client::{reorg_window_start, BitcoinClient, DetectorWindow, HeaderUpdate};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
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

        let saved = storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?;
        let Some(height) = storage.via_indexer_dal().get_or_seed_detector_tip(saved).await? else {
            return Ok(None);
        };
        let window = self.config.reorg_window();
        let first = reorg_window_start(height, window);
        let rows = storage.via_l1_block_dal().list_l1_blocks(first, window).await?;
        let update =
            self.headers.check(&self.btc_client, &self.config, first..=height, &rows, saved).await;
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
                let affects_saved = saved.is_some_and(|s| start <= i64::from(s.through().height));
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
