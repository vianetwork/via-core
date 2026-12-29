mod message_processors;
mod metrics;

use anyhow::Context;

use tokio::sync::watch;
use via_btc_client::{
    client::{ActiveCheckpoint, CheckpointStatus},
    indexer::{BitcoinInscriptionIndexer, ScannedBlocks, UpgradeScanMode, WithdrawalScanMode},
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
use zksync_types::btc_block::{ReplacedBlock, ScanCheckpoint};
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
        tip: u32,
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
                    tip,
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
                    if let MessageProcessorError::Internal(err) = err {
                        drop(storage);
                        ViaIndexerDal::retry_displacement(&pool, err, timer.period(), stop_receiver.changed()).await?;
                    }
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
    ) -> anyhow::Result<(ScanCheckpoint, ActiveCheckpoint)> {
        let proof = positions.proof;
        let start = self.open(proof).await?;
        let Some(payments) = positions.payments else { return Ok((proof, start)) };
        let ahead = self.open(payments).await?;
        if self.proofs_paused {
            return Ok((payments, ahead));
        }
        let end = start.end_height(self.config.block_confirmations, L1_BLOCKS_CHUNK);
        if end < payments.block.height {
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
        start
            .check_saved_headers(vec![(near.height.into(), near.hash.to_string())])
            .map_err(|_| near.replaced())?;
        Ok((joined, start))
    }

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> Result<(), MessageProcessorError> {
        let mut tx = BTC_WATCH_OWNER.begin(storage).await?;
        if tx.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
            return tx.commit().await.map_err(Into::into);
        }
        let positions = tx
            .via_indexer_dal()
            .watch_positions()
            .await?
            .context("Bitcoin watch has no checkpoint. Preserve state and reconcile.")?;
        METRICS.proof_continuity_blocked.set(i64::from(positions.payments.is_some()));

        let (saved, start) = match self.open_scan(positions).await {
            Ok(opened) => opened,
            Err(err) => {
                if let Some(&ReplacedBlock(block)) = err.downcast_ref() {
                    ViaIndexerDal::commit_displacement(tx, block).await?;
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

        let end = start.end_height(self.config.block_confirmations, L1_BLOCKS_CHUNK);
        let end = match positions.payments {
            Some(payments) if reads_proofs => end.min(payments.block.height),
            _ => end,
        };
        let hint_end = if end < saved.through().height { height } else { end };
        let Some((limit, rows)) = tx.via_l1_block_dal().scan_headers(height, hint_end).await?
        else {
            return tx.commit().await.map_err(Into::into);
        };
        let tip = limit.min(start.tip);
        let end = end.min(limit);
        let start = start.with_headers(&rows, limit);
        // Invalidation stays locked if the scan must roll back before recording a stop.
        tx.via_indexer_dal().lock_withdrawal_invalidation().await?;
        let wallet = wallets.bridge.script_pubkey();
        // An unread proof can still invalidate the source of a payment seen during a gap.
        let pending = if self.withdrawal_fulfillment.is_some() && positions.payments.is_none() {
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
            if end <= height {
                let confirmed = self.reconcile_withdrawals(&mut tx, tip, pending).await?;
                if confirmed > 0 {
                    // Detector rows may arrive between scans while fulfillment continues.
                    let through = tip.min(saved.through().height);
                    if through > height {
                        let rows = tx
                            .via_l1_block_dal()
                            .list_l1_blocks(i64::from(height) + 1, i64::from(through - height))
                            .await?;
                        start.check_saved_headers(rows)?;
                    }
                    self.indexer.client().confirm_progress(Some(saved), saved, tip.into()).await?;
                }
                tx.commit().await?;
                return Ok((None, confirmed));
            }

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
            // Proof and vote writes require a matching source header, even after a sparse import.
            tx.via_indexer_dal().store_watch_headers(scan.checkpoint, &scan.verified, rows).await?;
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
                self.reconcile_withdrawals(&mut tx, tip, pending).await?
            } else {
                0
            };
            // A proof on a discarded fork must not pause the verifier until restart.
            let mut minimum_tip =
                u64::from(scan.checkpoint.block.height) + self.config.block_confirmations;
            // Fulfillment records its accepted tip independently of scan depth.
            if confirmed > 0 {
                minimum_tip = minimum_tip.max(tip.into());
            }
            self.indexer
                .client()
                .confirm_progress(Some(saved), scan.checkpoint, minimum_tip)
                .await?;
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
                ViaIndexerDal::commit_displacement(owner, *block).await?;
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

    fn module_name() -> &'static str {
        "via_btc_watch"
    }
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
