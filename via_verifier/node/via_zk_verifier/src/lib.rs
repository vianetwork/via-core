use std::{str::FromStr, sync::Arc};

use anyhow::Context;
use metrics::{NoVerdictReason, METRICS};
use tokio::sync::watch;
use via_btc_client::{
    client::BitcoinClient,
    indexer::BitcoinInscriptionIndexer,
    types::{
        BitcoinTxid, FullInscriptionMessage, L1BatchDAReference, L1BatchDAReferenceInput,
        ProofDAReference,
    },
    utils::bytes_to_txid,
};
use via_consensus::consensus::BATCH_FINALIZATION_THRESHOLD;
use via_da_client::{pubdata::Pubdata, types::L2_BOOTLOADER_CONTRACT_ADDR};
use via_da_dispatcher_lib::blob::find_wrapped_proof;
use via_verification::{decode_prove_batch_data, verify_proof, ProveBatchData};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Verifier, VerifierDal,
};
use via_verifier_state::sync::ViaState;
use via_verifier_types::protocol_version::check_if_supported_sequencer_version;
use zksync_config::{ViaBtcWatchConfig, ViaVerifierConfig};
use zksync_da_client::{types::InclusionData, DataAvailabilityClient};
use zksync_object_store::{ObjectStore, ObjectStoreError};
use zksync_types::{protocol_version::ProtocolSemanticVersion, ProtocolVersionId, H160, H256};

mod metrics;
#[cfg(test)]
mod tests;

/// A batch approval recorded as a yes vote.
/// The verifier records nothing else, so a batch it cannot approve stops progress where it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Approval {
    Verified,
    /// Development mode accepted the batch without a proof, and it is persisted as unverified.
    DevAccepted,
}

#[derive(Debug)]
pub struct ViaVerifier {
    config: ViaVerifierConfig,
    pool: ConnectionPool<Verifier>,
    da_client: Box<dyn DataAvailabilityClient>,
    indexer: BitcoinInscriptionIndexer,
    state: ViaState,
    blob_store: Arc<dyn ObjectStore>,
}

impl ViaVerifier {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        config: ViaVerifierConfig,
        indexer: BitcoinInscriptionIndexer,
        pool: ConnectionPool<Verifier>,
        da_client: Box<dyn DataAvailabilityClient>,
        btc_client: Arc<BitcoinClient>,
        via_btc_watch_config: ViaBtcWatchConfig,
        blob_store: Arc<dyn ObjectStore>,
    ) -> anyhow::Result<Self> {
        let state = ViaState::new(btc_client, via_btc_watch_config);

        Ok(Self {
            config: config.clone(),
            pool,
            da_client,
            indexer,
            state,
            blob_store,
        })
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.config.polling_interval());
        let pool = self.pool.clone();

        // jscpd:ignore-start Each actor owns polling and cancellation. Verifier work adds another cancellation boundary.
        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }
            // jscpd:ignore-end

            let mut storage = tokio::select! {
                biased;
                _ = stop_receiver.changed() => break,
                storage = pool.connection_tagged("via_zk_verifier") => storage?,
            };
            let result = self.iterate(&mut storage, stop_receiver.changed()).await;
            match result {
                Ok(()) => {}
                Err(err) => {
                    METRICS.errors.inc();
                    let reason = err
                        .downcast_ref::<NoVerdict>()
                        .map_or(NoVerdictReason::Unclassified, |nv| nv.reason);
                    METRICS.non_verdicts[&reason].inc();
                    tracing::error!("Failed to process via_zk_verifier: {err:#}");
                    drop(storage);
                    ViaIndexerDal::retry_displacement(&pool, err, timer.period(), stop_receiver.changed()).await?;
                }
            }
        }

        tracing::info!("Stop signal received, via_zk_verifier is shutting down");
        Ok(())
    }

    pub async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<()> {
        self.iterate(storage, std::future::pending::<()>()).await
    }

    async fn iterate(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
        stop: impl std::future::Future,
    ) -> anyhow::Result<()> {
        tokio::pin!(stop);
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = report_watermarks(storage) => result?,
        };

        let Some(checkpoint) = self.state.synchronized_checkpoint_until(storage, &mut stop).await?
        else {
            return Ok(());
        };
        let pending = async {
            let wallets = storage.via_indexer_dal().wallets_at(checkpoint.block.height).await?;
            wallets.is_valid_verifier_address(self.config.wallet_address()?)?;
            let batch = storage
                .via_votes_dal()
                .get_first_not_verified_l1_batch_in_canonical_inscription_chain()
                .await?;
            Ok::<_, anyhow::Error>((wallets, batch))
        };
        let (wallets, batch) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = pending => result?,
        };
        if let Some((l1_batch_number, mut raw_tx_id, proof_height)) = batch {
            let latency = METRICS.verification_time.start();
            let db_raw_tx_id = H256(raw_tx_id.as_slice().try_into().with_context(|| {
                format!("Invalid proof transaction ID length for L1 batch {l1_batch_number}")
            })?);
            tracing::info!("New non executed l1_batch {l1_batch_number}, ready to be processed");

            let work = async {
                // A restart refreshes the cached set, even when the proof predates a rotation.
                // The wallets at the end of the preceding block authorized this proof.
                let opening_height = proof_height
                    .and_then(|height| u32::try_from(height).ok())
                    .filter(|&height| height <= checkpoint.block.height)
                    .and_then(|height| height.checked_sub(1))
                    .with_context(|| {
                        format!("Missing, mismatched or uncovered proof inclusion for L1 batch {l1_batch_number}")
                    })?;
                anyhow::ensure!(
                    self.indexer.get_state().verifiers == wallets.verifiers
                        && storage
                            .via_votes_dal()
                            .verifier_set_unchanged(opening_height, checkpoint.block.height)
                            .await?,
                    "Bitcoin verifier set changed. Reconcile pending proofs before voting."
                );
                let proof = self.check_proof(storage, l1_batch_number, &mut raw_tx_id).await?;
                let owner = BTC_WATCH_OWNER.begin(storage).await?;
                Ok::<_, anyhow::Error>((proof, owner))
            };
            let ((approval, pubdata, upgrade_tx_hash_opt), mut owner) = tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                result = work => result?,
            };

            let write = async {
                if owner.via_indexer_dal().ready_watch_checkpoint().await? != Some(checkpoint)
                    || !self.state.is_caught_up(checkpoint).await?
                {
                    return Ok::<_, anyhow::Error>(false);
                }
                // A verdict can wait on deposit or vote locks after the proof check.
                // Keep the watch owner while undoing stale writes and recording a replacement.
                let mut staged = owner.start_transaction().await?;
                let approved = record_approval(
                    &mut staged,
                    l1_batch_number,
                    db_raw_tx_id,
                    approval,
                    &pubdata,
                    upgrade_tx_hash_opt,
                    wallets.verifiers.len(),
                )
                .await?;
                if !approved || !self.state.is_caught_up(checkpoint).await? {
                    return Ok(false);
                }
                staged.commit().await?;
                Ok(true)
            };
            let result = tokio::select! {
                biased;
                result = write => result,
                _ = &mut stop => return Ok(()),
            };
            if let Some(zksync_types::btc_block::ReplacedBlock(block)) =
                result.as_ref().err().and_then(|error| error.downcast_ref())
            {
                ViaIndexerDal::commit_displacement(owner, *block).await?;
                return result.map(|_| ());
            }
            let committed = result?;
            owner.commit().await?;
            if committed {
                if approval == Approval::DevAccepted {
                    METRICS.dev_accepted_batches.inc();
                }
                latency.observe();
                tracing::info!("Approved l1 batch {l1_batch_number}: {approval:?}");
            }
        }

        Ok(())
    }

    async fn check_proof(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
        l1_batch_number: i64,
        raw_tx_id: &mut [u8],
    ) -> anyhow::Result<(Approval, Pubdata, Option<H256>)> {
        raw_tx_id.reverse();
        let proof_txid = bytes_to_txid(raw_tx_id).with_context(|| "Failed to parse tx_id")?;
        tracing::info!("trying to get proof_txid: {}", proof_txid);
        let proof_msgs = self.indexer.parse_transaction(&proof_txid).await?;
        let proof_da = match proof_msgs.as_slice() {
            [FullInscriptionMessage::ProofDAReference(a)] => a,
            other => return Err(unexpected_msgs(l1_batch_number, "ProofDAReference", other)),
        };

        let (proof_blob, batch_tx_id) = self
            .process_proof_da_reference(proof_da)
            .await
            .map_err(|err| no_verdict(NoVerdictReason::PackageUnavailable, l1_batch_number, err))?;

        let batch_msgs = self.indexer.parse_transaction(&batch_tx_id).await?;
        let batch_da = match batch_msgs.as_slice() {
            [FullInscriptionMessage::L1BatchDAReference(a)] => a,
            other => return Err(unexpected_msgs(l1_batch_number, "L1BatchDAReference", other)),
        };

        tracing::info!("Fetch l1 batch pubdata for blob id  {}", batch_da.input.blob_id);

        let (batch_blob, _) = self
            .process_batch_da_reference(batch_da)
            .await
            .map_err(|err| no_verdict(NoVerdictReason::PackageUnavailable, l1_batch_number, err))?;
        let mut pubdata = Pubdata::decode_pubdata(batch_blob.data.clone().to_vec())
            .map_err(|err| no_verdict(NoVerdictReason::MalformedPackage, l1_batch_number, err))?;

        let upgrade_tx_hash_opt = self.verify_upgrade_tx_hash(storage, &pubdata).await?;

        let mut protocol_version = storage
            .via_protocol_versions_dal()
            .latest_protocol_semantic_version()
            .await
            .context("Failed to load the latest protocol semantic version")?
            .ok_or_else(|| anyhow::anyhow!("Protocol version is missing"))?;

        if upgrade_tx_hash_opt.is_some() {
            // Exclude first log from deposit counts because it records protocol upgrade.
            pubdata.user_logs.remove(0);

            protocol_version = storage
                .via_protocol_versions_dal()
                .latest_semantic_version()
                .await
                .context("Failed to load the latest protocol semantic version")?
                .ok_or_else(|| anyhow::anyhow!("Protocol version is missing"))?;

            // Check verifier support before recording this protocol upgrade as executed.
            check_if_supported_sequencer_version(protocol_version)?;
        }

        let allowed_versions = storage
            .via_protocol_versions_dal()
            .semantic_versions_of_minor(protocol_version.minor)
            .await?;
        let approval = verify_batch_proof(
            &*self.blob_store,
            self.config.proof_verification_dev_mode,
            &batch_da.input,
            &allowed_versions,
            protocol_version.minor,
            &proof_blob.data,
        )
        .await?;
        tracing::info!("Proof check for l1 batch {l1_batch_number}: {approval:?}");
        Ok((approval, pubdata, upgrade_tx_hash_opt))
    }

    /// Check whether the first user_log corresponds to an upgrade transaction.
    pub async fn verify_upgrade_tx_hash(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
        pubdata: &Pubdata,
    ) -> anyhow::Result<Option<H256>> {
        if let Some(upgrade_tx_hash) = storage
            .via_protocol_versions_dal()
            .get_in_progress_upgrade_tx_hash()
            .await?
        {
            if let Some(log) = pubdata.user_logs.first() {
                if log.sender == H160::from_str(L2_BOOTLOADER_CONTRACT_ADDR)?
                    && log.key == upgrade_tx_hash
                {
                    tracing::info!("Found upgrade transaction in pubdata: {}", upgrade_tx_hash);
                    return Ok(Some(upgrade_tx_hash));
                }
            }
            return Ok(None);
        }
        Ok(None)
    }

    /// Processes a `ProofDAReference` message by retrieving the DA blob
    async fn process_proof_da_reference(
        &mut self,
        proof_msg: &ProofDAReference,
    ) -> anyhow::Result<(InclusionData, BitcoinTxid)> {
        let blob = self
            .da_client
            .get_inclusion_data(&proof_msg.input.blob_id)
            .await
            .with_context(|| "Failed to fetch the blob")?
            .ok_or_else(|| anyhow::anyhow!("Blob not found"))?;
        let batch_tx_id = proof_msg.input.l1_batch_reveal_txid;

        Ok((blob, batch_tx_id))
    }

    /// Processes an `L1BatchDAReference` message by retrieving the DA blob
    async fn process_batch_da_reference(
        &mut self,
        batch_msg: &L1BatchDAReference,
    ) -> anyhow::Result<(InclusionData, H256)> {
        let blob = self
            .da_client
            .get_inclusion_data(&batch_msg.input.blob_id)
            .await
            .with_context(|| "Failed to fetch the blob")?
            .ok_or_else(|| anyhow::anyhow!("Blob not found"))?;
        let hash = batch_msg.input.l1_batch_hash;

        Ok((blob, hash))
    }
}

/// Approves one batch from its proof package, or returns a `NoVerdict` error.
///
/// Steps:
/// 1. Decode the package, require one batch with at most one proof, and match it to the inscription.
/// 2. Fetch an omitted proof under every registered patch of the batch's protocol version.
/// 3. Approve a proof that verifies, or in development mode a proof found nowhere.
///    The caller's store must be designated for development before it records that approval.
///
/// Nothing here is conclusive evidence against the batch, because the proof's public inputs come from the package unauthenticated.
/// Every failure therefore records nothing, and the next poll retries the same batch.
async fn verify_batch_proof(
    blob_store: &dyn ObjectStore,
    dev_mode: bool,
    inscribed: &L1BatchDAReferenceInput,
    allowed_versions: &[ProtocolSemanticVersion],
    minor: ProtocolVersionId,
    proof_data: &[u8],
) -> anyhow::Result<Approval> {
    let batch = inscribed.l1_batch_index;
    let number = i64::from(batch.0);
    // Package this node could not decode may have been rebuilt by serving node, hence it waits rather than counts as invalid.
    // Engine API likewise separates missing data (SYNCING) from validation, but Via drops its INVALID-for-malformed rule:
    // https://github.com/ethereum/execution-apis/blob/5bcdc34a477b10af278c079525374e6a4046f291/src/engine/paris.md#L175-L179
    let mut prove_batch_data = decode_prove_batch_data(minor, proof_data)
        .and_then(|data| data.check_shape().map(|()| data))
        .map_err(|err| no_verdict(NoVerdictReason::MalformedPackage, number, err))?;

    // Package must name inscribed batch under local protocol version, because that version selects proof lookup.
    // zkSync's Executor matches whole batch records, commitments included, but inscription carries no commitment to bind:
    // https://github.com/matter-labs/era-contracts/blob/df2c3baabd8bf1ea7b82fb6aafa5ae550c0f9b80/l1-contracts/contracts/state-transition/chain-deps/facets/Executor.sol#L484-L500
    let claimed = (prove_batch_data.claimed_batch(), prove_batch_data.protocol_version_id());
    let expected = ((batch, inscribed.l1_batch_hash, inscribed.prev_l1_batch_hash), Some(minor));
    if claimed != expected {
        return Err(no_verdict(
            NoVerdictReason::MalformedPackage,
            number,
            anyhow::anyhow!("package claims {claimed:?}, inscription names {expected:?}"),
        ));
    }

    if !prove_batch_data.has_proof() {
        if allowed_versions.is_empty() {
            return Err(no_verdict(
                NoVerdictReason::ProofUnavailable,
                number,
                anyhow::anyhow!("no registered patch for protocol version {minor}"),
            ));
        }
        // Try each stored patch newest first because patches of one minor version share a verification key.
        // ZKsync Era's sender likewise tries allowed versions until it finds a stored proof.
        // https://github.com/matter-labs/zksync-era/blob/ff5f519b11cff863edcfa0f75af10fea113806b0/core/node/eth_sender/src/aggregator.rs#L1030-L1050
        let found = match &mut prove_batch_data {
            ProveBatchData::V27(data) => find_wrapped_proof(blob_store, batch, allowed_versions)
                .await
                .map(|proof| proof.map(|proof| data.proofs.push(proof)).is_some()),
            ProveBatchData::V28(data) => find_wrapped_proof(blob_store, batch, allowed_versions)
                .await
                .map(|proof| proof.map(|proof| data.proofs.push(proof)).is_some()),
        };
        // Batch waits on absent object, which may arrive later. Object that exists but will not decode is unusable.
        // Bitcoin Core's VerifyDB draws same line between data it lacks and data it cannot read:
        // https://github.com/bitcoin/bitcoin/blob/d82283950f5ff3b2116e705f931c6e89e5fdd0be/src/validation.cpp#L4451-L4462
        match found {
            Ok(true) => {}
            // Development acceptance needs absent proof, because external-node DA path rewrites `should_verify` from serving config.
            // zkSync's TestnetVerifier also skips only empty proof and verifies any other, but its empty proof is fixed calldata:
            // https://github.com/matter-labs/era-contracts/blob/df2c3baabd8bf1ea7b82fb6aafa5ae550c0f9b80/l1-contracts/contracts/state-transition/TestnetVerifier.sol#L14-L33
            Ok(false) if dev_mode => {
                // Local absence is acceptable only because store fence confines it to regtest.
                // Proof arriving later is never checked.
                tracing::warn!(
                    "No proof found for l1 batch {batch}, and development mode skips verification"
                );
                return Ok(Approval::DevAccepted);
            }
            Ok(false) => {
                return Err(no_verdict(
                    NoVerdictReason::ProofUnavailable,
                    number,
                    anyhow::anyhow!("no proof stored for batch {batch} under {allowed_versions:?}"),
                ))
            }
            Err(err @ ObjectStoreError::Serialization(_)) => {
                return Err(no_verdict(NoVerdictReason::MalformedPackage, number, err.into()))
            }
            Err(err) => {
                return Err(no_verdict(NoVerdictReason::ProofStoreError, number, err.into()))
            }
        }
    }

    // False result shows only that this proof fails for package's commitments, which nothing binds to inscription.
    // Lighthouse's proof engine likewise says failed proof says nothing about payload it claims to prove:
    // https://github.com/sigp/lighthouse/blob/de4ef4002115b6f94a42868114cabd66f7273328/beacon_node/proof_engine/src/lib.rs#L24-L30
    match verify_proof(prove_batch_data).await {
        Ok(true) => Ok(Approval::Verified),
        Ok(false) => Err(no_verdict(
            NoVerdictReason::ProofFailed,
            number,
            anyhow::anyhow!("proof does not verify"),
        )),
        Err(err) => Err(no_verdict(NoVerdictReason::VerificationError, number, err)),
    }
}

/// Reports how far indexing and verification have reached, read from the database on every poll.
/// Gauges set by the worker would reset on restart and stay ahead after a reorg, hiding a stall.
/// zkSync's house keeper likewise reports stage watermarks from the database, not from the workers:
/// https://github.com/matter-labs/zksync-era/blob/ff5f519b11cff863edcfa0f75af10fea113806b0/core/node/house_keeper/src/blocks_state_reporter.rs#L34-L81
async fn report_watermarks(storage: &mut Connection<'_, Verifier>) -> anyhow::Result<(u32, u32)> {
    let (indexed, valid) = storage.via_votes_dal().get_verification_watermarks().await?;
    METRICS.last_indexed_l1_batch.set(indexed as usize);
    METRICS.last_valid_l1_batch.set(valid as usize);
    Ok((indexed, valid))
}

/// Records an approval with its deposit, vote and upgrade effects in one transaction.
/// Returns false when a reorg started meanwhile, in which case nothing is written.
async fn record_approval(
    storage: &mut Connection<'_, Verifier>,
    l1_batch_number: i64,
    proof_reveal_tx_id: H256,
    approval: Approval,
    pubdata: &Pubdata,
    upgrade_tx_hash: Option<H256>,
    number_of_verifiers: usize,
) -> anyhow::Result<bool> {
    let mut transaction = storage.start_transaction().await?;
    // Read in transaction that records their statuses, next to reorg check below.
    let deposits = verify_op_priority_id(&mut transaction, l1_batch_number, pubdata).await?;

    let votable_transaction_id = transaction
        .via_votes_dal()
        .verify_votable_transaction(l1_batch_number, proof_reveal_tx_id, true)
        .await?;

    if approval == Approval::DevAccepted {
        transaction.via_votes_dal().mark_unverified_dev(votable_transaction_id).await?;
    }

    transaction
        .via_votes_dal()
        .finalize_transaction_if_needed(
            votable_transaction_id,
            BATCH_FINALIZATION_THRESHOLD,
            number_of_verifiers,
        )
        .await?;

    for (hash, status) in deposits {
        transaction
            .via_transactions_dal()
            .update_transaction(&hash, status, l1_batch_number)
            .await?;
    }

    transaction.via_votes_dal().delete_invalid_votable_transactions_if_exists().await?;

    if let Some(upgrade_tx_hash) = upgrade_tx_hash {
        transaction
            .via_protocol_versions_dal()
            .mark_upgrade_as_executed(upgrade_tx_hash, l1_batch_number)
            .await?;
    }

    // Dropping transaction on reorg rolls every write above back.
    if transaction.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
        return Ok(false);
    }

    transaction.commit().await?;
    Ok(true)
}

/// Returns the deposit statuses the batch settles, in priority order.
/// A missing or mismatched deposit can reflect an incomplete local index, so the verifier gives no verdict.
/// Via lacks the parent-state guarantee Bitcoin Core checks before processing inputs.
/// https://github.com/bitcoin/bitcoin/blob/e8e7e91a1144c378dff4da2e2a562eb0f3f2e1d6/src/validation.cpp#L2330-L2332
async fn verify_op_priority_id(
    storage: &mut Connection<'_, Verifier>,
    l1_batch_number: i64,
    pubdata: &Pubdata,
) -> anyhow::Result<Vec<(H256, bool)>> {
    let bootloader = H160::from_str(L2_BOOTLOADER_CONTRACT_ADDR)?;
    let deposit_logs: Vec<_> =
        pubdata.user_logs.iter().filter(|log| log.sender == bootloader).collect();

    let txs = storage
        .via_transactions_dal()
        .list_transactions_not_processed(deposit_logs.len() as i64)
        .await?;

    if txs.len() != deposit_logs.len() {
        return Err(no_verdict(
            NoVerdictReason::DepositIndexIncomplete,
            l1_batch_number,
            anyhow::anyhow!(
                "Verifier indexed {} unprocessed deposits, pubdata requires {}",
                txs.len(),
                deposit_logs.len(),
            ),
        ));
    }

    txs.iter()
        .zip(deposit_logs)
        .map(|(raw_tx_id, deposit_log)| {
            let indexed = H256::from_slice(raw_tx_id);
            if indexed != deposit_log.key {
                return Err(no_verdict(
                    NoVerdictReason::DepositMismatch,
                    l1_batch_number,
                    anyhow::anyhow!(
                        "next indexed deposit is {indexed}, pubdata settles {}",
                        deposit_log.key
                    ),
                ));
            }
            Ok((deposit_log.key, !deposit_log.value.is_zero()))
        })
        .collect()
}

/// Marks an error as leaving a batch without a verdict, which `run` counts once by reason.
#[derive(Debug)]
struct NoVerdict {
    reason: NoVerdictReason,
    l1_batch_number: i64,
}

impl std::fmt::Display for NoVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no verdict for l1 batch {}: {:?}", self.l1_batch_number, self.reason)
    }
}

/// A missing verdict blocks later batches. The next poll retries it without a separate queue.
/// Citrea retries proofs from an explicit list of pending proofs.
/// https://github.com/chainwayxyz/citrea/blob/f11527f94344d5dc4576ccb9589d5713fb8f7238/crates/fullnode/src/da_block_handler.rs#L941-L1000
fn no_verdict(reason: NoVerdictReason, l1_batch_number: i64, err: anyhow::Error) -> anyhow::Error {
    err.context(NoVerdict { reason, l1_batch_number })
}

/// A transaction always parses to the same messages, so anything but the one expected message never changes on a later poll.
fn unexpected_msgs(
    l1_batch_number: i64,
    expected: &str,
    got: &[FullInscriptionMessage],
) -> anyhow::Error {
    no_verdict(
        NoVerdictReason::MalformedPackage,
        l1_batch_number,
        anyhow::anyhow!("expected one {expected} message, got {got:?}"),
    )
}
