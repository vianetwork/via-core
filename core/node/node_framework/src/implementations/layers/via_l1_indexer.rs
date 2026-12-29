use anyhow::Context;
use via_btc_client::indexer::BitcoinInscriptionIndexer;
use via_indexer::L1Indexer;
use via_indexer_storage_init::ViaIndexerStorageInitializer;
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};

use crate::{
    implementations::resources::{
        pools::{IndexerPool, PoolResource},
        via_btc_client::BtcClientResource,
    },
    service::StopReceiver,
    task::{Task, TaskId},
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

#[derive(Debug)]
pub struct L1IndexerLayer {
    pub btc_watch_config: ViaBtcWatchConfig,
    pub genesis: ViaGenesisConfig,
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
    #[context(task)]
    pub l1_indexer: L1Indexer,
}

#[async_trait::async_trait]
impl WiringLayer for L1IndexerLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "l1_indexer_layer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let pool = input.indexer_pool.get().await?;
        let client = input
            .btc_client_resource
            .bridge
            .context("Missing Bitcoin client for the history reader")?;
        let initializer = ViaIndexerStorageInitializer::new(
            pool.clone(),
            input.btc_client_resource.default,
            self.genesis,
            L1Indexer::module_name(),
            self.btc_watch_config.restart_indexing,
        );
        let wallets = initializer.indexer_wallets().await?;
        let scanner = BitcoinInscriptionIndexer::new(client, wallets.into());
        Ok(Output {
            l1_indexer: L1Indexer::new(self.btc_watch_config, scanner, pool),
        })
    }
}

#[async_trait::async_trait]
impl Task for L1Indexer {
    fn id(&self) -> TaskId {
        "l1_indexer".into()
    }

    async fn run(self: Box<Self>, stop_receiver: StopReceiver) -> anyhow::Result<()> {
        (*self).run(stop_receiver.0).await
    }
}
