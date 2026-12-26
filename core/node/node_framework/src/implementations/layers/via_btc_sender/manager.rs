use anyhow::Context;
use via_btc_client::inscriber::Inscriber;
use via_btc_sender::btc_inscription_manager::ViaBtcInscriptionManager;
use zksync_config::{configs::via_wallets::ViaWallet, ViaBtcSenderConfig};

use crate::{
    service::StopReceiver,
    task::{Task, TaskId},
    wiring_layer::{WiringError, WiringLayer},
    IntoContext,
};

/// Sends the sequencer's inscriptions using the main node's Bitcoin watch depth.
#[derive(Debug)]
pub struct ViaInscriptionManagerLayer {
    watch_confirmations: u64,
    config: ViaBtcSenderConfig,
    wallet: ViaWallet,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    #[context(task)]
    pub via_btc_inscription_manager: ViaBtcInscriptionManager,
}

impl ViaInscriptionManagerLayer {
    pub fn new(config: ViaBtcSenderConfig, wallet: ViaWallet, watch_confirmations: u64) -> Self {
        Self {
            config,
            wallet,
            watch_confirmations,
        }
    }
}

#[async_trait::async_trait]
impl WiringLayer for ViaInscriptionManagerLayer {
    type Input = super::aggregator::Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "via_btc_inscription_manager_layer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let master_pool = input.master_pool.get().await?;
        let client = input
            .btc_client_resource
            .btc_sender
            .context("Missing sequencer Bitcoin sender")?;
        let inscriber = Inscriber::new(client, &self.wallet.private_key, None)
            .await
            .context("Initializing sequencer inscriber")?;
        let via_btc_inscription_manager = ViaBtcInscriptionManager::new(
            inscriber,
            master_pool,
            self.config,
            self.watch_confirmations,
            input.btc_client_resource.sender_observer.map(|client| client as _),
        );
        Ok(Output {
            via_btc_inscription_manager,
        })
    }
}

#[async_trait::async_trait]
impl Task for ViaBtcInscriptionManager {
    fn id(&self) -> TaskId {
        "via_btc_inscription_manager".into()
    }

    async fn run(self: Box<Self>, stop_receiver: StopReceiver) -> anyhow::Result<()> {
        (*self).run(stop_receiver.0).await
    }
}
