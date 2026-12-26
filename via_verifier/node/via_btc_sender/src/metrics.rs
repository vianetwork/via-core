use std::time::Duration;

use via_verifier_dal::{Connection, ConnectionPool, Verifier, VerifierDal};
use vise::{Buckets, Counter, EncodeLabelSet, EncodeLabelValue, Histogram, Metrics, Unit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelSet, EncodeLabelValue)]
#[metrics(label = "block_number_variant", rename_all = "snake_case")]
enum L1BatchVariant {
    Indexed,
    Voted,
    Finalized,
    Rejected,
}

#[derive(Debug, Metrics)]
#[metrics(prefix = "via_verifier_btc_sender")]
pub struct ViaBtcSenderMetrics {
    /// Time spent reading inscription metrics from the database.
    #[metrics(buckets = Buckets::LATENCIES, unit = Unit::Seconds)]
    metrics_latency: Histogram<Duration>,

    /// Time taken to broadcast a transaction
    #[metrics(buckets = Buckets::LATENCIES, unit = Unit::Seconds)]
    pub broadcast_time: Histogram<Duration>,

    /// Time between inscription submission and confirmation
    #[metrics(buckets = Buckets::exponential(60.0..=86400.0, 5.0), unit = vise::Unit::Seconds)]
    pub inscription_confirmation_time: Histogram<Duration>,

    /// Error when broadcast a transaction.
    pub l1_transient_errors: Counter,

    /// Errors
    pub errors: Counter,
}

via_btc_client::inscription_gauges!(
    "via_verifier_btc_sender",
    L1BatchVariant,
    Verifier,
    via_block_dal
);

impl SenderGauges {
    async fn read_batch_numbers(&self, tx: &mut Connection<'_, Verifier>) -> anyhow::Result<()> {
        let mut votes = tx.via_votes_dal();
        self.last_known_l1_block[&L1BatchVariant::Finalized]
            .set(votes.get_last_finalized_l1_batch().await?.unwrap_or_default() as usize);
        self.last_known_l1_block[&L1BatchVariant::Voted]
            .set(votes.get_last_voted_l1_batch().await? as usize);
        self.last_known_l1_block[&L1BatchVariant::Rejected]
            .set(votes.get_first_rejected_l1_batch().await?.map_or(0, |row| row.0 as usize));
        self.last_known_l1_block[&L1BatchVariant::Indexed]
            .set(votes.get_last_votable_l1_batch().await? as usize);
        Ok(())
    }
}

#[vise::register]
pub static METRICS: vise::Global<ViaBtcSenderMetrics> = vise::Global::new();
