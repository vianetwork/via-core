use anyhow::Context;
use bincode::serialize;
use bitcoin::hashes::Hash;
use tokio::sync::watch;
use via_btc_client::inscriber::InscriberInfo;
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_shared_metrics::BlockL1Stage;
use zksync_types::{
    btc_inscription_operations::ViaBtcInscriptionRequestType, via_btc_sender::ViaBtcInscriptionRequest,
};

use crate::metrics::{record_batch, start_observer, METRICS};

via_btc_client::inscription_manager!(
    Core,
    btc_sender_dal,
    list_inflight_inscription_ids,
    is_valid_sequencer_address
);

impl ViaBtcInscriptionManager {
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

    async fn update_inscription_status(
        &mut self,
        storage: &mut Connection<'_, Core>,
    ) -> anyhow::Result<()> {
        self.inscriber.sync_context_with_blockchain().await?;

        let inflight_inscriptions_ids = storage.btc_sender_dal().list_inflight_inscription_ids().await?;

        if inflight_inscriptions_ids.is_empty() {
            return Ok(());
        }

        let (saved, wallets) = storage.via_indexer_dal().inscription_source().await?;
        wallets.is_valid_sequencer_address(self.inscriber.inscriber_address()?)?;
        let tip = self.inscriber.verified_tip(saved).await;
        storage.via_indexer_dal().retain_displacement(tip).await?;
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

                    if let Ok(kind) = inscription.request_type.parse::<ViaBtcInscriptionRequestType>() {
                        record_batch(inscription.id, BlockL1Stage::Mined, kind);
                    }
                    METRICS.track_inscription_confirmation(last_inscription_history.created_at);
                }
            }
        }

        Ok(())
    }

    async fn record_inscription(
        storage: &mut Connection<'_, Core>,
        tx: &ViaBtcInscriptionRequest,
        inscribe_info: InscriberInfo,
        sent_at_block: i64,
    ) -> anyhow::Result<()> {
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
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/btc_inscription_manager_test.rs"]
pub(crate) mod test_support;
