use vise::{Counter, EncodeLabelSet, EncodeLabelValue, Family, Gauge, LabeledFamily, Metrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelValue, EncodeLabelSet)]
#[metrics(label = "stage", rename_all = "snake_case")]
pub enum InscriptionStage {
    IndexedL1Batch,
    Upgrade,
    Finalized,
    Reorg,
    Vote,
}

pub(crate) type ScanProgress = std::collections::HashMap<InscriptionStage, usize>;

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_verifier_btc_watch")]
pub struct ViaVerifierBtcWatcherMetrics {
    #[metrics(labels = ["role", "address"])]
    pub system_wallets: LabeledFamily<(String, String), Counter, 2>,

    /// Number of inscriptions processed, labeled by type.
    pub inscriptions_processed: Family<InscriptionStage, Gauge<usize>>,

    /// Deposit processed.
    pub deposit: Counter,

    /// Withdrawal confirmed.
    pub withdrawal_confirmed: Counter,

    /// Errors
    pub errors: Counter,

    /// The replaced block that stopped the reader until an operator reconciles it, otherwise 0.
    pub stopped_at: Gauge<u64>,

    /// The highest Bitcoin block with enough work above it.
    pub settled_block: Gauge<u64>,

    /// 1 while the payment position is ahead of proofs, including during replay, otherwise 0.
    pub proof_continuity_blocked: Gauge,
}

#[vise::register]
pub static METRICS: vise::Global<ViaVerifierBtcWatcherMetrics> = vise::Global::new();
