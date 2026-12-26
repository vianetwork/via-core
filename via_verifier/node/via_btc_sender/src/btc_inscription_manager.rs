use anyhow::Context;
use bincode::serialize;
use tokio::sync::watch;
use via_btc_client::inscriber::InscriberInfo;
use via_verifier_dal::{Connection, ConnectionPool, Verifier, VerifierDal};
use zksync_types::via_btc_sender::ViaBtcInscriptionRequest;

use crate::metrics::{start_observer, METRICS};

via_btc_client::inscription_manager!(
    Verifier,
    via_btc_sender_dal,
    get_inflight_inscriptions,
    is_valid_verifier_address
);

impl ViaBtcInscriptionManager {
    // jscpd:ignore-start Verifier shutdown must interrupt its own timer, independent of the sequencer.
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
                tracing::error!("Failed to process btc_sender_inscription_manager: {err:#}");
                drop(storage);
                via_verifier_dal::via_indexer_dal::ViaIndexerDal::retry_displacement(
                    &self.pool, err, timer.period(), stop_receiver.changed(),
                )
                .await
                .context("Verifier Bitcoin sender stopped before confirming the recovery marker")?;
            }
        }

        tracing::info!("Stop signal received, btc_sender is shutting down");
        Ok(())
    }

    async fn update_inscription_status(
        &mut self,
        storage: &mut Connection<'_, Verifier>,
    ) -> anyhow::Result<()> {
        self.inscriber.sync_context_with_blockchain().await?;

        let inflight_inscriptions = storage.via_btc_sender_dal().get_inflight_inscriptions().await?;

        for inscription in inflight_inscriptions {
            if let Some(last_inscription_history) =
                storage.via_btc_sender_dal().get_last_inscription_request_history(inscription.id).await?
            {
                let is_confirmed = self
                    .inscriber
                    .get_client()
                    .await
                    .check_tx_confirmation(&last_inscription_history.reveal_tx_id, self.config.block_confirmations)
                    .await?;

                if is_confirmed {
                    storage
                        .via_btc_sender_dal()
                        .confirm_inscription(inscription.id, last_inscription_history.id)
                        .await?;
                    tracing::info!(
                        "Inscription confirmed {reveal_tx}",
                        reveal_tx = last_inscription_history.reveal_tx_id,
                    );

                    METRICS.track_inscription_confirmation(last_inscription_history.created_at);
                }
            }
        }

        Ok(())
    }

    async fn record_inscription(
        storage: &mut Connection<'_, Verifier>,
        tx: &ViaBtcInscriptionRequest,
        inscribe_info: InscriberInfo,
        sent_at_block: i64,
    ) -> anyhow::Result<()> {
        let signed_commit_tx =
            serialize(&inscribe_info.final_commit_tx.tx).with_context(|| "Error serializing the commit tx")?;

        let signed_reveal_tx =
            serialize(&inscribe_info.final_reveal_tx.tx).with_context(|| "Error serializing the reveal tx")?;

        let actual_fees =
            inscribe_info.reveal_tx_output_info._reveal_fee + inscribe_info.commit_tx_output_info.commit_tx_fee;

        tracing::info!(
            "New inscription created {commit_tx} {reveal_tx}",
            commit_tx = inscribe_info.final_commit_tx.txid,
            reveal_tx = inscribe_info.final_reveal_tx.txid,
        );

        storage
            .via_btc_sender_dal()
            .insert_inscription_request_history(
                inscribe_info.final_commit_tx.txid.to_string(),
                inscribe_info.final_reveal_tx.txid.to_string(),
                tx.id,
                signed_commit_tx,
                signed_reveal_tx,
                actual_fees.to_sat() as i64,
                sent_at_block,
            )
            .await?;
        Ok(())
    }
}
