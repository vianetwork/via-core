use vise::{Counter, EncodeLabelSet, EncodeLabelValue, Family, Gauge, Metrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelValue)]
#[metrics(rename_all = "snake_case")]
pub enum ErrorKind {
    PartialSignature,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
pub struct VerifierErrorLabel {
    pub pubkey: String,
    pub kind: ErrorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelValue)]
#[metrics(rename_all = "snake_case")]
pub enum SigningSizeStage {
    Admission,
    Serving,
    Response,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
pub struct SigningSizeLabel {
    pub stage: SigningSizeStage,
}

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_verifier_coordinator")]
pub struct ViaVerifierCoordinatorMetrics {
    /// The time duration to process a session in seconds.
    pub session_time: Gauge<usize>,

    /// Verifier errors
    pub errors: Counter,

    /// Verifier signatures error
    pub verifier_errors: Family<VerifierErrorLabel, Counter>,

    /// Last withdrawal source check before sending shares.
    /// A refusal is -1, no check since startup is 0 and a match is 1.
    pub withdrawal_share_source_check: Gauge,

    /// Signing size refusals, with a bounded stage label and no round/key labels.
    pub signing_size_refusals: Family<SigningSizeLabel, Counter>,
}

#[vise::register]
pub static METRICS: vise::Global<ViaVerifierCoordinatorMetrics> = vise::Global::new();

#[test]
fn withdrawal_source_check_exports_an_unlabelled_signer_decision() {
    static SIGNER: vise::Global<ViaVerifierCoordinatorMetrics> = vise::Global::new();
    let mut registry = vise::Registry::empty();
    registry.register_metrics(&*SIGNER);
    let gauge = SIGNER.withdrawal_share_source_check.clone();
    for decision in [0, -1, 1] {
        gauge.set(decision);
        let mut text = String::new();
        registry.encode(&mut text, vise::Format::OpenMetricsForPrometheus).unwrap();
        let sample = format!("via_verifier_coordinator_withdrawal_share_source_check {decision}");
        assert!(text.lines().any(|line| line == sample));
    }
}
