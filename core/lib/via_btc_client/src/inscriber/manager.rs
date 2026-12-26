// The two DALs expose distinct connection types and different inflight rows.
// Keep their wallet checks explicit at the binding site and their polling loops in each node.
#[macro_export]
macro_rules! inscription_manager {
    ($db:ty, $dal:ident, $inflight:ident, $authorize:ident) => {
        #[derive(Debug)]
        pub struct ViaBtcInscriptionManager {
            inscriber: $crate::inscriber::Inscriber,
            observer: Option<$crate::inscriber::observer::SenderObserver>,
            config: zksync_config::ViaBtcSenderConfig,
            watch_confirmations: u64,
            pool: ConnectionPool<$db>,
        }

        impl ViaBtcInscriptionManager {
            pub fn new(
                inscriber: $crate::inscriber::Inscriber,
                pool: ConnectionPool<$db>,
                config: zksync_config::ViaBtcSenderConfig,
                watch_confirmations: u64,
                observer_client: Option<std::sync::Arc<dyn $crate::traits::BitcoinOps>>,
            ) -> Self {
                let observer = start_observer(observer_client, &inscriber, &pool, &config);
                Self { inscriber, observer, config, pool, watch_confirmations }
            }

            pub(crate) async fn loop_iteration(
                &mut self,
                storage: &mut Connection<'_, $db>,
            ) -> anyhow::Result<()> {
                if let Some(observer) = &self.observer {
                    observer.invalidate();
                }
                if storage.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
                    return Ok(());
                }
                self.update_inscription_status(storage).await?;
                let inflight = storage.$dal().$inflight().await?.len();
                let available = self.config.max_txs_in_flight.saturating_sub(i64::try_from(inflight)?);
                if available > 0 {
                    for request in storage.$dal().list_new_inscription_request(available).await? {
                        self.send_inscription_tx(storage, &request).await?;
                    }
                }
                if let Some(observer) = &self.observer {
                    observer.refresh(&self.inscriber, self.config.poll_interval());
                }
                Ok(())
            }

            pub(crate) async fn send_inscription_tx(
                &mut self,
                storage: &mut Connection<'_, $db>,
                tx: &ViaBtcInscriptionRequest,
            ) -> anyhow::Result<()> {
                let mut indexer = storage.via_indexer_dal();
                let (saved, wallets) = indexer.inscription_source().await?;
                wallets.$authorize(self.inscriber.inscriber_address()?)?;
                let admit = indexer.admit_inscription(
                    saved,
                    &wallets,
                    self.watch_confirmations,
                    self.inscriber.verified_tip(saved),
                );
                let latency = METRICS.broadcast_time.start();
                let (info, height) = self.inscriber
                    .inscribe_at_checkpoint(tx, &METRICS.l1_transient_errors, admit)
                    .await?;
                latency.observe();
                Self::record_inscription(storage, tx, info, height).await
            }
        }
    };
}
