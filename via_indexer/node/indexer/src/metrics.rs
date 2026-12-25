use vise::{Gauge, Metrics};

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_verifier_btc_watch")]
pub struct ViaVerifierBtcWatcherMetrics {
    /// Persisted scan checkpoint: the next scan starts at the following block.
    pub last_indexed_block_number: Gauge<usize>,

    /// Bitcoin chain tip, compared with `last_indexed_block_number` to show indexer lag.
    pub current_block_number: Gauge<usize>,
}

#[vise::register]
pub static METRICS: vise::Global<ViaVerifierBtcWatcherMetrics> = vise::Global::new();
