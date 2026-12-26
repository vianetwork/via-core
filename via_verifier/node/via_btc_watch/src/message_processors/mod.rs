use via_btc_client::types::IndexerError;
use via_verifier_dal::DalError;
use zksync_types::H256;

pub(super) use governance_upgrade::process_upgrades;
pub(super) use l1_to_l2::store_deposits;
pub(super) use verifier::process_verifier_messages;
pub(super) use withdrawal::observe_withdrawals;

mod governance_upgrade;
mod l1_to_l2;
mod verifier;
mod withdrawal;

#[derive(Debug, Clone, thiserror::Error)]
#[error("proof continuity gap: expected batch {expected_batch} after {canonical_parent:?}, observed batch {observed_batch} with parent {observed_parent:?}, proof {proof_txid:?} at Bitcoin {source_height}/{source_hash}; ingestion paused, reconcile canonical history before restarting")]
pub(super) struct ProofContinuityGap {
    pub expected_batch: u32,
    pub canonical_parent: Option<H256>,
    pub observed_batch: u32,
    pub observed_parent: H256,
    pub proof_txid: H256,
    pub source_height: u32,
    pub source_hash: bitcoin::BlockHash,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum MessageProcessorError {
    #[error(transparent)]
    ProofContinuityGap(Box<ProofContinuityGap>),
    #[error("internal processing error: {0:?}")]
    Internal(#[from] anyhow::Error),
}

impl From<IndexerError> for MessageProcessorError {
    fn from(err: IndexerError) -> Self {
        MessageProcessorError::Internal(err.into())
    }
}

impl From<DalError> for MessageProcessorError {
    fn from(err: DalError) -> Self {
        MessageProcessorError::Internal(err.generalize())
    }
}
