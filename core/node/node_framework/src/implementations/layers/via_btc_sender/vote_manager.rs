use anyhow::Context;
use via_btc_client::inscriber::Inscriber;
use via_verifier_btc_sender::btc_inscription_manager::ViaBtcInscriptionManager;
use zksync_config::{configs::via_wallets::ViaWallet, ViaBtcSenderConfig};

use crate::{
    implementations::resources::{
        pools::{PoolResource, VerifierPool},
        via_btc_client::BtcClientResource,
    },
    service::StopReceiver,
    task::{Task, TaskId},
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

/// Sends verifier votes using the verifier's Bitcoin watch depth.
#[derive(Debug)]
pub struct ViaInscriptionManagerLayer {
    pub sender_config: ViaBtcSenderConfig,
    pub wallet: ViaWallet,
    pub watch_confirmations: u64,
}

#[derive(Debug, FromContext)]
#[context(crate = crate)]
pub struct Input {
    pub verifier_pool: PoolResource<VerifierPool>,
    pub btc_client_resource: BtcClientResource,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    #[context(task)]
    pub via_btc_inscription_manager: ViaBtcInscriptionManager,
}

#[async_trait::async_trait]
impl WiringLayer for ViaInscriptionManagerLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "via_btc_inscription_manager_layer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let client = input
            .btc_client_resource
            .btc_sender
            .context("Missing verifier vote sender")?;
        let inscriber = Inscriber::new(client, &self.wallet.private_key, None)
            .await
            .context("Initializing verifier vote inscriber")?;

        Ok(Output {
            via_btc_inscription_manager: ViaBtcInscriptionManager::new(
                inscriber,
                input.verifier_pool.get().await?,
                self.sender_config,
                self.watch_confirmations,
                input.btc_client_resource.sender_observer.map(|client| client as _),
            ),
        })
    }
}

// jscpd:ignore-start This verifier task has its own concrete type and keeps the existing task ID in its service.
#[async_trait::async_trait]
impl Task for ViaBtcInscriptionManager {
    fn id(&self) -> TaskId {
        "via_btc_inscription_manager".into()
    }

    async fn run(self: Box<Self>, stop_receiver: StopReceiver) -> anyhow::Result<()> {
        (*self).run(stop_receiver.0).await
    }
}
// jscpd:ignore-end
