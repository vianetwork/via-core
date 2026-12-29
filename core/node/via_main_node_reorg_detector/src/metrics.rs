use vise::{Counter, EncodeLabelSet, EncodeLabelValue, Family, Gauge, Metrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelValue, EncodeLabelSet)]
#[metrics(label = "stage", rename_all = "snake_case")]
pub enum ReorgType {
    /// Saved work depends on the displaced branch. Recovery requires review.
    Hard,
    /// Recovery discarded only headers above all consumed Bitcoin evidence.
    Soft,
}

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_reorg_detector")]
pub struct ViaReorgMetrics {
    /// Detect when a reorg is found and set the first affected block.
    pub reorg_type: Family<ReorgType, Gauge<usize>>,
    /// Counter to store the layer errors.
    pub errors: Counter,
}

#[vise::register]
pub static METRICS: vise::Global<ViaReorgMetrics> = vise::Global::new();
