use anyhow::{Context, Result};
use bincode::serialize;
use bitcoin::hashes::Hash;
use tokio::sync::watch;
use via_btc_client::inscriber::Inscriber;
use zksync_config::ViaBtcSenderConfig;
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_shared_metrics::BlockL1Stage;
use zksync_types::{
    btc_inscription_operations::ViaBtcInscriptionRequestType, via_btc_sender::ViaBtcInscriptionRequest,
};

use crate::metrics::METRICS;

#[derive(Debug)]
pub struct ViaBtcInscriptionManager {
    inscriber: Inscriber,
    config: ViaBtcSenderConfig,
    watch_confirmations: u64,
    pool: ConnectionPool<Core>,
}

impl ViaBtcInscriptionManager {
    pub fn new(
        inscriber: Inscriber,
        pool: ConnectionPool<Core>,
        config: ViaBtcSenderConfig,
        watch_confirmations: u64,
    ) -> Self {
        Self { inscriber, config, pool, watch_confirmations }
    }

    // jscpd:ignore-start The main sender owns its polling and shutdown independently of the verifier and aggregator.
    pub async fn run(mut self, mut stop_receiver: watch::Receiver<bool>) -> anyhow::Result<()> {
        let mut timer = tokio::time::interval(self.config.poll_interval());

        while !*stop_receiver.borrow_and_update() {
            tokio::select! {
                _ = timer.tick() => { /* continue iterations */ }
                _ = stop_receiver.changed() => break,
            }
            let mut storage = self.pool.connection_tagged("via_btc_sender").await?;
            // jscpd:ignore-end

            if let Err(err) = self.loop_iteration(&mut storage).await {
                METRICS.manager_errors.inc();
                tracing::error!("Failed to process btc_sender_inscription_manager: {err:#}");
                drop(storage);
                zksync_dal::via_indexer_dal::ViaIndexerDal::retry_displacement(
                    &self.pool, err, timer.period(), stop_receiver.changed(),
                )
                .await
                .context("Main Bitcoin sender stopped before confirming the recovery marker")?;
            }
        }

        tracing::info!("Stop signal received, btc_sender is shutting down");
        Ok(())
    }

    async fn loop_iteration(
        &mut self,
        storage: &mut Connection<'_, Core>,
    ) -> Result<(), anyhow::Error> {
        if storage.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
            return Ok(());
        }

        self.update_inscription_status(storage).await?;
        let balance = self.inscriber.get_balance().await?;
        METRICS.btc_sender_account_balance[&self.config.wallet_address.clone()]
            .set(balance as usize);
        self.send_new_inscription_txs(storage).await?;
        Ok(())
    }

    async fn update_inscription_status(
        &mut self,
        storage: &mut Connection<'_, Core>,
    ) -> anyhow::Result<()> {
        self.inscriber.sync_context_with_blockchain().await?;

        let inflight_inscriptions_ids = storage.btc_sender_dal().list_inflight_inscription_ids().await?;

        METRICS.inflight_inscriptions.set(inflight_inscriptions_ids.len());
        METRICS.track_block_numbers(storage).await;
        if inflight_inscriptions_ids.is_empty() {
            return Ok(());
        }

        let mut report_blocked_l1_batch_inscription: Option<u32> = None;

        let (saved, wallets) = storage.via_indexer_dal().inscription_source().await?;
        wallets.is_valid_sequencer_address(self.inscriber.inscriber_address()?)?;
        let tip = self.inscriber.get_client().await.verified_tip(saved).await;
        let current_block = storage.via_indexer_dal().retain_displacement(tip).await?;
        for inscription_id in inflight_inscriptions_ids {
            if let Some(last_inscription_history) =
                storage.btc_sender_dal().get_last_inscription_request_history(inscription_id).await?
            {
                let is_confirmed = self
                    .inscriber
                    .get_client()
                    .await
                    .check_tx_confirmation(&last_inscription_history.reveal_tx_id, self.config.block_confirmations)
                    .await?;

                if is_confirmed {
                    let inscription = storage
                        .btc_sender_dal()
                        .confirm_inscription(inscription_id, last_inscription_history.id)
                        .await?;
                    tracing::info!(
                        "Inscription confirmed {reveal_tx}",
                        reveal_tx = last_inscription_history.reveal_tx_id,
                    );

                    METRICS
                        .track_btc_tx_metrics(
                            storage,
                            BlockL1Stage::Mined,
                            vec![(inscription.id as u32, ViaBtcInscriptionRequestType::from(inscription.request_type))],
                        )
                        .await;

                    METRICS.track_inscription_confirmation(last_inscription_history.created_at);
                } else {
                    if last_inscription_history.sent_at_block + self.config.stuck_inscription_block_number() as i64
                        > current_block as i64
                    {
                        continue;
                    }

                    if report_blocked_l1_batch_inscription.is_none() {
                        let l1_batch_number = storage
                            .via_blocks_dal()
                            .get_first_stuck_l1_batch_number_inscription_request(
                                self.config.stuck_inscription_block_number(),
                                current_block,
                            )
                            .await?;

                        METRICS.report_blocked_l1_batch_inscription.set(l1_batch_number as usize);

                        report_blocked_l1_batch_inscription = Some(l1_batch_number);

                        tracing::debug!(
                            "Inscription {} stuck for more than {} block.",
                            last_inscription_history.reveal_tx_id,
                            self.config.stuck_inscription_block_number()
                        );
                    }
                }
            }
        }

        Ok(())
    }

    async fn send_new_inscription_txs(&mut self, storage: &mut Connection<'_, Core>) -> anyhow::Result<()> {
        let number_inflight_txs = storage.btc_sender_dal().list_inflight_inscription_ids().await?.len();

        tracing::debug!("Inflight inscriptions: {count}", count = number_inflight_txs);

        let number_of_available_slots_for_inscription_txs =
            self.config.max_txs_in_flight.saturating_sub(number_inflight_txs as i64);

        tracing::debug!(
            "Available slots to process inscriptions: {count}",
            count = number_of_available_slots_for_inscription_txs
        );

        if number_of_available_slots_for_inscription_txs > 0 {
            let list_new_inscription_request = storage
                .btc_sender_dal()
                .list_new_inscription_request(number_of_available_slots_for_inscription_txs)
                .await?;

            for inscription in list_new_inscription_request {
                self.send_inscription_tx(storage, &inscription).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn send_inscription_tx(
        &mut self,
        storage: &mut Connection<'_, Core>,
        tx: &ViaBtcInscriptionRequest,
    ) -> anyhow::Result<()> {
        let mut indexer = storage.via_indexer_dal();
        let (saved, wallets) = indexer.inscription_source().await?;
        wallets.is_valid_sequencer_address(self.inscriber.inscriber_address()?)?;

        let watch_confirmations = self.watch_confirmations;
        let latency = METRICS.broadcast_time.start();
        let (inscribe_info, sent_at_block) = self
            .inscriber
            .inscribe_at_checkpoint(tx, |client| async move {
                indexer
                    .admit_inscription(
                        saved,
                        &wallets,
                        watch_confirmations,
                        client.verified_tip(saved),
                    )
                    .await
            })
            .await
            .inspect_err(|_| {
                METRICS.l1_transient_errors.inc();
            })?;
        latency.observe();

        let commit = inscribe_info.final_commit_tx;
        let reveal = inscribe_info.final_reveal_tx;
        let actual_fees = inscribe_info.reveal_tx_output_info._reveal_fee
            + inscribe_info.commit_tx_output_info.commit_tx_fee;

        tracing::info!("New inscription created {}", reveal.txid);

        storage
            .btc_sender_dal()
            .insert_inscription_request_history(
                commit.txid.as_raw_hash().as_byte_array(),
                reveal.txid.as_raw_hash().as_byte_array(),
                tx.id,
                &serialize(&commit.tx).context("Error serializing the commit tx")?,
                &serialize(&reveal.tx).context("Error serializing the reveal tx")?,
                actual_fees.to_sat() as i64,
                sent_at_block,
            )
            .await?;
        METRICS.pending_inscription_requests.dec_by(1);
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/btc_inscription_manager_test.rs"]
pub(crate) mod test_support;
