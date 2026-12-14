use via_indexer::L1Indexer;
use via_indexer_storage_init::ViaIndexerStorageInitializer;
use zksync_config::configs::via_consensus::ViaGenesisConfig;

use crate::{
    implementations::resources::{
        pools::{IndexerPool, PoolResource},
        via_btc_client::BtcClientResource,
        via_system_wallet::ViaSystemWalletsResource,
    },
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

#[derive(Debug)]
pub struct ViaIndexerStorageInitializerLayer {
    via_genesis_config: ViaGenesisConfig,
    restart_indexing: bool,
}

#[derive(Debug, FromContext)]
#[context(crate = crate)]
pub struct Input {
    pub indexer_pool: PoolResource<IndexerPool>,
    pub btc_client_resource: BtcClientResource,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    pub system_wallets_resource: ViaSystemWalletsResource,
}

impl ViaIndexerStorageInitializerLayer {
    pub fn new(via_genesis_config: ViaGenesisConfig, restart_indexing: bool) -> Self {
        Self {
            via_genesis_config,
            restart_indexing,
        }
    }
}

#[async_trait::async_trait]
impl WiringLayer for ViaIndexerStorageInitializerLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "Via_indexer_storage_initializer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let client = input.btc_client_resource.default;
        let pool = input.indexer_pool.get().await?;

        let initializer = ViaIndexerStorageInitializer::new(
            pool,
            client.clone(),
            self.via_genesis_config,
            L1Indexer::module_name(),
            self.restart_indexing,
        );
        let system_wallets = initializer.indexer_wallets().await?;
        let system_wallets_resource = ViaSystemWalletsResource::from(system_wallets);

        Ok(Output {
            system_wallets_resource,
        })
    }
}
