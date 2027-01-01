mod message_processors;
mod metrics;

use anyhow::Context;

use tokio::sync::watch;
use via_btc_client::{
    client::{ActiveCheckpoint, CheckpointStatus, HEAD_MAX_AGE},
    indexer::{BitcoinInscriptionIndexer, ScannedBlocks, UpgradeScanMode, WithdrawalScanMode},
    traits::BitcoinOps,
};
use via_musig2::{transaction_builder::TransactionBuilder, types::TransactionBuilderConfig};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, WatchPositions, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Verifier, VerifierDal,
};
use via_verifier_types::{
    protocol_version::check_if_supported_sequencer_version,
    withdrawal_observation::WithdrawalObservation,
};
use zksync_types::btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint};
use zksync_config::{configs::via_btc_watch::L1_BLOCKS_CHUNK, ViaBtcWatchConfig};

use crate::{message_processors::MessageProcessorError, metrics::METRICS};

#[cfg(test)]
mod test;

#[derive(Debug)]
pub struct VerifierBtcWatch {
    config: ViaBtcWatchConfig,
    indexer: BitcoinInscriptionIndexer,
    pool: ConnectionPool<Verifier>,
    withdrawal_builder: TransactionBuilder,
    withdrawal_fulfillment: Option<WithdrawalFulfillment>,
    // Retry a known gap on restart, without replaying it on every payment poll.
    proofs_paused: bool,
    // A replacement that the database has not accepted yet.
    unsaved_stop: Option<BitcoinBlock>,
}

struct WithdrawalFulfillment {
    config: TransactionBuilderConfig,
    confirmations: u32,
}

impl std::fmt::Debug for WithdrawalFulfillment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WithdrawalFulfillment")
            .field("confirmations", &self.confirmations)
            .finish_non_exhaustive()
    }
}

impl VerifierBtcWatch {
    pub fn new(
        config: ViaBtcWatchConfig,
        indexer: BitcoinInscriptionIndexer,
        pool: ConnectionPool<Verifier>,
    ) -> anyhow::Result<Self> {
        let withdrawal_builder = TransactionBuilder::new(indexer.client().clone())?;
        Ok(Self {
            config,
            indexer,
            pool,
            withdrawal_builder,
            withdrawal_fulfillment: None,
            proofs_paused: false,
            unsaved_stop: None,
        })
    }

    pub fn with_withdrawal_fulfillment(
        mut self, config: TransactionBuilderConfig, confirmations: u32,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(confirmations > 0, "Withdrawal fulfillment requires positive confirmations");
        self.withdrawal_fulfillment = Some(WithdrawalFulfillment { config, confirmations });
        Ok(self)
    }

    async fn reconcile_withdrawals(
        &self,
        storage: &mut Connection<'_, Verifier>,
        through: u32,
        observations: Vec<WithdrawalObservation>,
    ) -> anyhow::Result<u64> {
        let Some(policy) = &self.withdrawal_fulfillment else {
            return Ok(0);
        };
        let mut confirmed = 0;
        let wallet = policy.config.bridge_address.script_pubkey();
        for observation in observations {
            let references = observation.withdrawals.iter().map(|output| output.reference.clone()).collect::<Vec<_>>();
            let requests =
                match storage.via_withdrawal_dal().load_expected_withdrawals(wallet.as_bytes(), &references).await {
                    Ok(requests) => requests,
                    Err(err) => {
                        tracing::debug!("Withdrawal expected evidence not ready: {err:#}");
                        continue;
                    }
                };
            if let Err(err) =
                self.withdrawal_builder.verify_observed_withdrawal(&observation, &requests, &policy.config)
            {
                tracing::warn!("Withdrawal observation remains held: {err:#}");
                continue;
            }
            if storage
                .via_withdrawal_dal()
                .fulfill_withdrawal_observation(
                    wallet.as_bytes(),
                    &observation,
                    &requests,
                    through,
                    policy.confirmations,
                )
                .await?
            {
                confirmed += 1;
            }
        }
        Ok(confirmed)
    }

    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.config.poll_interval());
        let pool = self.pool.clone();

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }

            let mut storage = pool.connection_tagged(VerifierBtcWatch::module_name()).await?;
            match self.loop_iteration(&mut storage).await {
                Ok(()) => { /* everything went fine */ }
                Err(err) => {
                    METRICS.errors.inc();
                    tracing::error!("Error processing new blocks: {err:?}");
                }
            }
        }

        tracing::info!("Stop signal received, via_btc_watch is shutting down");
        Ok(())
    }

    async fn open(&self, saved: ScanCheckpoint) -> anyhow::Result<ActiveCheckpoint> {
        match self.indexer.client().check_checkpoint(saved).await? {
            CheckpointStatus::Active(start) => Ok(start),
            CheckpointStatus::Replaced(block) => Err(block.replaced()),
        }
    }

    /// Both saved positions must stay active, whichever one the next scan continues from.
    async fn open_scan(
        &self,
        positions: WatchPositions,
        settled: u32,
    ) -> anyhow::Result<(ScanCheckpoint, ActiveCheckpoint)> {
        let proof = positions.proof;
        let start = self.open(proof).await?;
        let Some(payments) = positions.payments else { return Ok((proof, start)) };
        let ahead = self.open(payments).await?;
        if self.proofs_paused {
            return Ok((payments, ahead));
        }
        if scan_end(proof, settled) < payments.block.height {
            return Ok((proof, start));
        }
        // Rejoining keeps only the furthest late proposal.
        // Both positions must lie on one active path before the nearer one can be dropped.
        let (near, far) = if proof.through().height < payments.through().height {
            (proof.through(), payments.through())
        } else {
            (payments.through(), proof.through())
        };
        let joined = ScanCheckpoint { block: proof.block, required: Some(far) };
        let start = self.open(joined).await?;
        if !start.descends_from(near) {
            return Err(near.replaced());
        }
        Ok((joined, start))
    }

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> Result<(), MessageProcessorError> {
        // jscpd:ignore-start Each reader owns its transaction and metrics.
        let mut tx = BTC_WATCH_OWNER.begin(storage).await?;
        let stopped = tx.via_indexer_dal().stopped_at().await?;
        METRICS.stopped_at.set(stopped);
        if stopped > 0 {
            return tx.commit().await.map_err(Into::into);
        }
        // jscpd:ignore-end
        if let Some(block) = self.unsaved_stop {
            return Ok(self.stop(tx, block).await?);
        }
        let positions = tx
            .via_indexer_dal()
            .watch_positions()
            .await?
            .context("Bitcoin watch has no checkpoint. Preserve state and reconcile.")?;
        METRICS.proof_continuity_blocked.set(i64::from(positions.payments.is_some()));

        let client = self.indexer.client().clone();
        let head = client.head(HEAD_MAX_AGE).await?;
        let settled = head.settled().height;
        METRICS.settled_block.set(settled.into());
        // An idle poll can still settle payments, but needs no path from Bitcoin.
        let opened = if positions.payments.is_none() && head.is_at(positions.proof) {
            Ok((positions.proof, None))
        } else {
            self.open_scan(positions, settled).await.map(|(saved, start)| (saved, Some(start)))
        };
        let (saved, start) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                if let Some(&ReplacedBlock(block)) = err.downcast_ref() {
                    self.stop(tx, block).await?;
                }
                return Err(err.into());
            }
        };
        // A proof gap leaves proofs behind while payments continue.
        // After a restart, proofs are retried up to the saved payments before payments continue.
        let reads_proofs = positions.payments.is_none() || !self.proofs_paused;
        let reads_payments = positions.payments.is_none() || self.proofs_paused;
        if let Some(version) =
            tx.via_protocol_versions_dal().latest_protocol_semantic_version().await?
        {
            check_if_supported_sequencer_version(version)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        let height = saved.block.height;
        let wallets = tx.via_indexer_dal().wallets_at(height).await?;
        // Replaying proofs uses historical wallets, which can predate a bridge rotation.
        if reads_payments
            && self
                .withdrawal_fulfillment
                .as_ref()
                .is_some_and(|policy| policy.config.bridge_address != wallets.bridge)
        {
            return Err(anyhow::anyhow!(
                "Withdrawal fulfillment wallet differs from the current bridge wallet"
            )
            .into());
        }

        let end = scan_end(saved, settled);
        let end = match positions.payments {
            Some(payments) if reads_proofs => end.min(payments.block.height),
            _ => end,
        };
        // Invalidation stays locked if the scan must roll back before recording a stop.
        tx.via_indexer_dal().lock_withdrawal_invalidation().await?;
        let wallet = wallets.bridge.script_pubkey();
        // An unread proof can still invalidate the source of a payment seen during a gap.
        // Nothing is final while the saved position itself is not settled.
        let pending = if self.withdrawal_fulfillment.is_some()
            && positions.payments.is_none()
            && height <= settled
        {
            tx.via_withdrawal_dal().pending_withdrawal_observations(wallet.as_bytes()).await?
        } else {
            Vec::new()
        };

        // Wallet verification and reconciliation can write before a scan discovers a replacement.
        let rechecks_saved = end > height || !pending.is_empty();
        let mut owner = None;
        let mut tx = if rechecks_saved { owner.insert(tx).start_transaction().await? } else { tx };
        let mut progress = metrics::ScanProgress::new();
        let staged: Result<_, MessageProcessorError> = async {
            if reads_payments {
                tx.via_withdrawal_dal().verify_withdrawal_wallet(wallet.as_bytes()).await?;
            }
            let Some(start) = start.filter(|_| end > height) else {
                let confirmed = self.reconcile_withdrawals(&mut tx, height, pending).await?;
                if confirmed > 0 {
                    client.confirm_scan(saved, saved).await?;
                }
                tx.commit().await?;
                return Ok((None, confirmed));
            };

            let upgrades =
                if reads_proofs { UpgradeScanMode::Required } else { UpgradeScanMode::Ignore };
            let withdrawals = if reads_payments {
                WithdrawalScanMode::Required
            } else {
                WithdrawalScanMode::Ignore
            };
            let mut indexer = self.indexer.clone().with_withdrawal_mode(withdrawals);
            indexer.update_system_wallets(wallets);
            let mut scan = indexer.scan(start, end, upgrades).await?;
            // Proof and vote writes require a matching source header.
            tx.via_indexer_dal().store_watch_headers(scan.checkpoint, &scan.verified).await?;
            let mut deposits = 0;
            let mut gap = None;
            if reads_proofs {
                let mut proofs = tx.start_transaction().await?;
                match stage_proofs(&mut proofs, &mut indexer, &mut scan, positions, &mut progress)
                    .await
                {
                    Ok(stored) => {
                        proofs.commit().await?;
                        deposits = stored;
                    }
                    Err(MessageProcessorError::ProofContinuityGap(found)) => {
                        proofs
                            .rollback()
                            .await
                            .with_context(|| format!("Rolling back proofs blocked by {found}"))?;
                        progress.clear();
                        gap = Some(found);
                    }
                    Err(err) => return Err(err),
                }
            }
            if reads_payments {
                let messages = std::mem::take(&mut scan.messages);
                message_processors::observe_withdrawals(&mut tx, messages).await?;
                if gap.is_some() || !reads_proofs {
                    tx.via_indexer_dal().advance_payments(scan.checkpoint, &scan.wallets).await?;
                }
            }

            // A replacement proof in this scan can invalidate a payment reaching maturity now.
            let confirmed = if gap.is_none() && positions.payments.is_none() {
                self.reconcile_withdrawals(&mut tx, scan.checkpoint.block.height, pending).await?
            } else {
                0
            };
            // A proof on a discarded fork must not pause the verifier until restart.
            client.confirm_scan(saved, scan.checkpoint).await?;
            // Proofs from another branch must not replace the blocks that payments were read from.
            if let Some(paid) = positions.payments.filter(|_| reads_proofs) {
                client.confirm_progress(Some(paid), paid).await?;
            }
            tx.commit().await?;
            Ok((Some((scan, deposits, gap)), confirmed))
        }
        .await;
        if let Some(owner) = owner {
            let replaced = match &staged {
                Err(MessageProcessorError::Internal(err)) => err.downcast_ref::<ReplacedBlock>(),
                _ => None,
            };
            if let Some(ReplacedBlock(block)) = replaced {
                self.stop(owner, *block).await?;
            } else {
                owner.commit().await?;
            }
        }
        let (scanned, confirmed) = staged?;
        for (stage, value) in progress {
            METRICS.inscriptions_processed[&stage].set(value);
        }
        METRICS.withdrawal_confirmed.inc_by(confirmed);
        let Some((scan, deposits, gap)) = scanned else { return Ok(()) };
        let last = scan.checkpoint.block;
        METRICS.deposit.inc_by(deposits);
        // Replaying proofs rereads wallet changes already counted with the payments.
        if reads_payments {
            for wallet in scan.changed_wallets() {
                METRICS.system_wallets[&wallet].inc();
            }
        }
        if let Some(gap) = gap {
            METRICS.proof_continuity_blocked.set(1);
            self.proofs_paused = true;
            return Err(MessageProcessorError::ProofContinuityGap(gap));
        }
        if reads_proofs {
            self.proofs_paused = false;
            if positions.payments.is_some_and(|paid| last == paid.block) {
                METRICS.proof_continuity_blocked.set(0);
            }
        }
        tracing::info!(
            reads_proofs,
            reads_payments,
            "The verifier processed Bitcoin blocks from {} to {}",
            height + 1,
            last.height
        );
        Ok(())
    }

    async fn stop(
        &mut self,
        owner: Connection<'_, Verifier>,
        block: BitcoinBlock,
    ) -> anyhow::Result<()> {
        ViaIndexerDal::commit_displacement(owner, block, &mut self.unsaved_stop).await?;
        METRICS.stopped_at.set(block.height.into());
        Ok(())
    }

    fn module_name() -> &'static str {
        "via_btc_watch"
    }
}

fn scan_end(saved: ScanCheckpoint, settled: u32) -> u32 {
    settled.min(saved.block.height.saturating_add(L1_BLOCKS_CHUNK))
}

/// A missing proof must undo every effect that relies on complete history, including the position.
async fn stage_proofs(
    storage: &mut Connection<'_, Verifier>,
    indexer: &mut BitcoinInscriptionIndexer,
    scan: &mut ScannedBlocks,
    positions: WatchPositions,
    progress: &mut metrics::ScanProgress,
) -> Result<u64, MessageProcessorError> {
    storage.via_indexer_dal().advance_proofs(positions, scan.checkpoint, &scan.wallets).await?;
    let upgrades = std::mem::take(&mut scan.upgrades);
    message_processors::process_upgrades(storage, upgrades, progress).await?;
    let deposits = message_processors::store_deposits(storage, &scan.messages).await?;
    message_processors::process_verifier_messages(storage, &scan.messages, indexer, progress)
        .await?;
    Ok(deposits)
}
