use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};

use crate::{
    implementations::resources::{
        pools::{MasterPool, PoolResource},
        via_btc_client::BtcClientResource,
        via_system_wallet::ViaSystemWalletsResource,
    },
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

#[derive(Debug)]
pub struct ViaNodeStorageInitializerLayer {
    pub via_genesis_config: Option<ViaGenesisConfig>,
    pub via_btc_watch_config: ViaBtcWatchConfig,
}

#[derive(Debug, FromContext)]
#[context(crate = crate)]
pub struct Input {
    pub master_pool: PoolResource<MasterPool>,
    pub btc_client_resource: BtcClientResource,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    pub system_wallets_resource: ViaSystemWalletsResource,
}

#[async_trait::async_trait]
impl WiringLayer for ViaNodeStorageInitializerLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "Via_node_storage_initializer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let wallets = via_node_storage_init::initialize_storage(
            input.master_pool.get().await?,
            input.btc_client_resource.default,
            self.via_genesis_config,
            self.via_btc_watch_config,
        )
        .await?;

        Ok(Output {
            system_wallets_resource: ViaSystemWalletsResource::from(wallets),
        })
    }
}
