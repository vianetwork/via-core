use anyhow::Context;
use tokio::sync::watch;
use via_btc_client::inscriber::SignedInscription;
use via_verifier_dal::{Connection, ConnectionPool, Verifier, VerifierDal};
use zksync_types::via_btc_sender::{ViaBtcInscriptionRequest, ViaBtcInscriptionRequestHistory};

use crate::metrics::{start_observer, METRICS};

via_btc_client::inscription_manager!(Verifier, via_btc_sender_dal, is_valid_verifier_address);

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

    fn stored_id(id: &bitcoin::Txid) -> String {
        id.to_string()
    }

    async fn prepare(
        &self,
        storage: &mut Connection<'_, Verifier>,
        request: &ViaBtcInscriptionRequest,
    ) -> anyhow::Result<SignedInscription> {
        let held = storage.via_btc_sender_dal().withheld_commits().await?;
        self.inscriber.prepare_request(request, held).await
    }

    async fn confirm(
        &self,
        storage: &mut Connection<'_, Verifier>,
        request: &ViaBtcInscriptionRequest,
        pair: &ViaBtcInscriptionRequestHistory,
    ) -> anyhow::Result<()> {
        if storage.via_btc_sender_dal().confirm_inscription(request.id, pair.id).await? {
            METRICS.track_inscription_confirmation(pair.created_at);
        }
        Ok(())
    }
}
