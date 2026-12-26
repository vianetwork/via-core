mod message_processors;
mod metrics;

use anyhow::Context;

use tokio::sync::watch;
use via_btc_client::{
    client::CheckpointStatus,
    indexer::{BitcoinInscriptionIndexer, UpgradeScanMode, WithdrawalScanMode},
};
use via_musig2::{transaction_builder::TransactionBuilder, types::TransactionBuilderConfig};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    Connection, ConnectionPool, Verifier, VerifierDal,
};
use via_verifier_types::{
    protocol_version::check_if_supported_sequencer_version,
    withdrawal_observation::WithdrawalObservation,
};
use zksync_types::btc_block::ReplacedBlock;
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
    proof_gap: Option<Box<message_processors::ProofContinuityGap>>,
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
            indexer: indexer.with_withdrawal_mode(WithdrawalScanMode::Required),
            pool,
            withdrawal_builder,
            withdrawal_fulfillment: None,
            proof_gap: None,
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

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> Result<(), MessageProcessorError> {
        let mut tx = BTC_WATCH_OWNER.begin(storage).await?;
        let Some(saved) = tx.via_indexer_dal().ready_watch_checkpoint().await? else {
            tx.commit().await?;
            return Ok(());
        };

        // A proof gap pauses ingestion until restart. A replaced checkpoint still blocks withdrawals.
        let status = self.indexer.client().check_checkpoint(saved).await?;
        let start = match status {
            CheckpointStatus::Active(start) => start,
            CheckpointStatus::Replaced(block) => {
                ViaIndexerDal::commit_displacement(tx, block).await?;
                return Err(block.replaced().into());
            }
        };
        if self.proof_gap.is_some() {
            return tx.commit().await.map_err(Into::into);
        }
        if let Some(version) =
            tx.via_protocol_versions_dal().latest_protocol_semantic_version().await?
        {
            check_if_supported_sequencer_version(version)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        let height = saved.block.height;
        let wallets = tx.via_indexer_dal().wallets_at(height).await?;
        if self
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
        let pending = if self.withdrawal_fulfillment.is_some() {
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
            tx.via_withdrawal_dal().verify_withdrawal_wallet(wallet.as_bytes()).await?;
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

            self.indexer.update_system_wallets(wallets);
            let mut scan = self.indexer.scan(start, end, UpgradeScanMode::Required).await?;
            // Proof and vote writes require a matching source header, even after a sparse import.
            tx.via_indexer_dal()
                .advance_watch(scan.checkpoint, &scan.verified, rows, &scan.wallets)
                .await?;
            message_processors::process_upgrades(
                &mut tx,
                std::mem::take(&mut scan.upgrades),
                &mut progress,
            )
            .await?;
            let deposits = message_processors::store_deposits(&mut tx, &scan.messages).await?;
            let gap = match message_processors::process_verifier_messages(
                &mut tx,
                &scan.messages,
                &mut self.indexer,
                &mut progress,
            )
            .await
            {
                Ok(()) => {
                    let messages = std::mem::take(&mut scan.messages);
                    message_processors::observe_withdrawals(&mut tx, messages).await?;
                    None
                }
                Err(MessageProcessorError::ProofContinuityGap(gap)) => Some(gap),
                Err(err) => return Err(err),
            };

            // A replacement proof in this scan can invalidate a payment reaching maturity now.
            let confirmed = if gap.is_none() {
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
            if let Some(gap) = gap {
                tx.rollback()
                    .await
                    .with_context(|| format!("Rolling back scan blocked by {gap}"))?;
                METRICS.proof_continuity_blocked.set(1);
                self.proof_gap = Some(gap.clone());
                return Err(MessageProcessorError::ProofContinuityGap(gap));
            }
            tx.commit().await?;
            Ok((Some((scan, deposits)), confirmed))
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
        let Some((scan, deposits)) = scanned else { return Ok(()) };
        let last = scan.checkpoint.block;
        METRICS.deposit.inc_by(deposits);
        for wallet in scan.changed_wallets() {
            METRICS.system_wallets[&wallet].inc();
        }
        tracing::info!(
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
