use via_btc_client::indexer::BitcoinInscriptionIndexer;
use via_btc_watch::BtcWatch;
use zksync_config::ViaBtcWatchConfig;

use crate::{
    implementations::resources::{self, pools::{MasterPool, PoolResource}},
    service::StopReceiver,
    task::{Task, TaskId},
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

/// Main and external nodes share the Bitcoin watcher. Only the main node applies upgrades.
#[derive(Debug)]
pub struct BtcWatchLayer {
    pub via_btc_watch_config: ViaBtcWatchConfig,
    pub is_main_node: bool,
}

#[derive(Debug, FromContext)]
#[context(crate = crate)]
pub struct Input {
    pub master_pool: PoolResource<MasterPool>,
    pub btc_client_resource: resources::via_btc_client::BtcClientResource,
    pub system_wallets_resource: resources::via_system_wallet::ViaSystemWalletsResource,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    #[context(task)]
    pub btc_watch: BtcWatch,
}

#[async_trait::async_trait]
impl WiringLayer for BtcWatchLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "via_btc_watch_layer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let indexer = BitcoinInscriptionIndexer::new(
            input.btc_client_resource.default,
            input.system_wallets_resource.0,
        );
        let btc_watch = BtcWatch::new(
            self.via_btc_watch_config,
            indexer,
            input.master_pool.get().await?,
            self.is_main_node,
        )
        .await?;
        Ok(Output { btc_watch })
    }
}

#[async_trait::async_trait]
impl Task for BtcWatch {
    fn id(&self) -> TaskId {
        "via_btc_watch".into()
    }

    async fn run(self: Box<Self>, stop_receiver: StopReceiver) -> anyhow::Result<()> {
        (*self).run(stop_receiver.0).await
    }
}
