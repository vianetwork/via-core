use std::{
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use vise::{Buckets, Counter, EncodeLabelSet, EncodeLabelValue, Histogram, Metrics, Unit};
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_shared_metrics::{BlockL1Stage, BlockStage, APP_METRICS};
use zksync_types::{
    aggregated_operations::AggregatedActionType, btc_inscription_operations::ViaBtcInscriptionRequestType,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelSet, EncodeLabelValue)]
#[metrics(label = "block_number_variant", rename_all = "snake_case")]
enum BlockNumberVariant {
    Latest,
    Finalized,
}

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_btc_sender")]
pub struct ViaBtcSenderMetrics {
    /// Time spent reading inscription metrics from the database.
    #[metrics(buckets = Buckets::LATENCIES, unit = Unit::Seconds)]
    metrics_latency: Histogram<Duration>,

    /// Time taken to broadcast a transaction
    #[metrics(buckets = Buckets::LATENCIES, unit = Unit::Seconds)]
    pub broadcast_time: Histogram<Duration>,

    /// Time taken to prepare inscription data
    #[metrics(buckets = Buckets::LATENCIES, unit = Unit::Seconds)]
    pub inscription_preparation_time: Histogram<Duration>,

    /// Time between inscription submission and confirmation
    #[metrics(buckets = Buckets::exponential(60.0..=86400.0, 5.0), unit = vise::Unit::Seconds)]
    pub inscription_confirmation_time: Histogram<Duration>,

    /// Error when broadcast a transaction.
    pub l1_transient_errors: Counter,

    /// Aggregator errors.
    pub aggregator_errors: Counter,

    /// Manager errors.
    pub manager_errors: Counter,
}

via_btc_client::inscription_gauges!(
    "via_btc_sender",
    BlockNumberVariant,
    Core,
    via_blocks_dal,
    pending_inscription_requests
);

impl SenderGauges {
    async fn read_batch_numbers(&self, tx: &mut Connection<'_, Core>) -> anyhow::Result<()> {
        self.last_known_l1_block[&BlockNumberVariant::Latest]
            .set(tx.blocks_dal().get_sealed_l1_batch_number().await?.map_or(0, |b| b.0 as usize));
        self.last_known_l1_block[&BlockNumberVariant::Finalized]
            .set(tx.via_blocks_dal().get_last_finalized_l1_batch().await? as usize);
        let events = BATCH_EVENTS
            .try_lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default();
        if !events.is_empty() {
            let ids: Vec<_> = events.iter().map(|event| event.id).collect();
            for (index, batch) in tx.via_blocks_dal().inscription_batch_statistics(&ids).await? {
                let event = &events[index];
                APP_METRICS.block_latency[&event.stage]
                    .observe(Duration::from_secs(event.time.saturating_sub(batch.timestamp)));
                let l1 = u64::from(batch.l1_tx_count);
                APP_METRICS.processed_txs[&event.stage.into()]
                    .inc_by(l1 + u64::from(batch.l2_tx_count));
                APP_METRICS.processed_l1_txs[&event.stage.into()].inc_by(l1);
            }
        }
        Ok(())
    }
}

struct BatchEvent {
    id: i32,
    stage: BlockStage,
    time: u64,
}

// These app counters are best effort. A stuck observer must never backpressure producers.
// Keep only a bounded sample of committed events, with no retries on missing statistics.
static BATCH_EVENTS: Mutex<Vec<BatchEvent>> = Mutex::new(Vec::new());

pub(super) fn record_batch(id: i64, l1_stage: BlockL1Stage, kind: ViaBtcInscriptionRequestType) {
    let (Ok(id), Ok(mut events)) = (i32::try_from(id), BATCH_EVENTS.try_lock()) else { return };
    if events.len() < 64 {
        let stage = BlockStage::L1 { l1_stage, tx_type: AggregatedActionType::from(kind) };
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        events.push(BatchEvent { id, stage, time });
    }
}

#[vise::register]
pub static METRICS: vise::Global<ViaBtcSenderMetrics> = vise::Global::new();
