use via_btc_client::client::CheckpointStatus;
use vise::{Gauge, Metrics};

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_verifier_btc_watch")]
pub struct ViaVerifierBtcWatcherMetrics {
    /// Persisted scan checkpoint: the next scan starts at the following block.
    pub last_indexed_block_number: Gauge<usize>,

    /// Bitcoin tip at the last checkpoint check, or NaN if it failed or found a replaced block.
    pub current_block_number: Gauge<f64>,
}

impl ViaVerifierBtcWatcherMetrics {
    pub fn report_tip(&self, check: &anyhow::Result<CheckpointStatus>) {
        self.current_block_number.set(match check {
            Ok(CheckpointStatus::Active(start)) => f64::from(start.tip),
            _ => f64::NAN,
        });
    }
}

#[vise::register]
pub static METRICS: vise::Global<ViaVerifierBtcWatcherMetrics> = vise::Global::new();
