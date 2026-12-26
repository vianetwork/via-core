use anyhow::Context;
use bitcoin::hashes::Hash;
use tokio::sync::watch;
use via_btc_client::inscriber::SignedInscription;
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_shared_metrics::BlockL1Stage;
use zksync_types::{
    btc_inscription_operations::ViaBtcInscriptionRequestType,
    via_btc_sender::{ViaBtcInscriptionRequest, ViaBtcInscriptionRequestHistory},
};

use crate::metrics::{record_batch, start_observer, METRICS};

via_btc_client::inscription_manager!(Core, btc_sender_dal, is_valid_sequencer_address);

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

    fn stored_id(id: &bitcoin::Txid) -> &[u8] {
        id.as_raw_hash().as_byte_array()
    }

    async fn prepare(
        &self,
        _storage: &mut Connection<'_, Core>,
        request: &ViaBtcInscriptionRequest,
    ) -> anyhow::Result<SignedInscription> {
        self.inscriber.prepare_request(request, Vec::new()).await
    }

    async fn confirm(
        &self,
        storage: &mut Connection<'_, Core>,
        request: &ViaBtcInscriptionRequest,
        pair: &ViaBtcInscriptionRequestHistory,
    ) -> anyhow::Result<()> {
        let (saved, wallets) = storage.via_indexer_dal().inscription_source().await?;
        wallets.is_valid_sequencer_address(self.inscriber.inscriber_address()?)?;
        let tip = self.inscriber.verified_tip(saved).await;
        storage.via_indexer_dal().retain_displacement(tip).await?;
        if storage.btc_sender_dal().confirm_inscription(request.id, pair.id).await? {
            if let Ok(kind) = request.request_type.parse::<ViaBtcInscriptionRequestType>() {
                record_batch(request.id, BlockL1Stage::Mined, kind);
            }
            METRICS.track_inscription_confirmation(pair.created_at);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/btc_inscription_manager_test.rs"]
pub(crate) mod test_support;
