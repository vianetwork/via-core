use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};

use crate::{
    implementations::resources::{
        pools::{PoolResource, VerifierPool},
        via_btc_client::BtcClientResource,
        via_system_wallet::ViaSystemWalletsResource,
    },
    wiring_layer::{WiringError, WiringLayer},
    FromContext, IntoContext,
};

/// Wiring layer for via verifier initialization.
#[derive(Debug)]
pub struct ViaVerifierInitLayer {
    pub via_genesis_config: ViaGenesisConfig,
    pub via_btc_watch_config: ViaBtcWatchConfig,
    pub proof_verification_dev_mode: bool,
}

// jscpd:ignore-start Each layer owns its context type. Sharing it would couple independent task outputs.
#[derive(Debug, FromContext)]
#[context(crate = crate)]
pub struct Input {
    pub master_pool: PoolResource<VerifierPool>,
    pub btc_client_resource: BtcClientResource,
}
// jscpd:ignore-end

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    pub system_wallets_resource: ViaSystemWalletsResource,
}

#[async_trait::async_trait]
impl WiringLayer for ViaVerifierInitLayer {
    type Input = Input;
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "via_verifier_init_layer"
    }

    async fn wire(self, input: Self::Input) -> Result<Self::Output, WiringError> {
        let pool = input.master_pool.get().await?;
        let client = input.btc_client_resource.verifier.unwrap();

        let wallets = via_verifier_storage_init::initialize_storage(
            pool,
            client,
            self.via_genesis_config,
            self.via_btc_watch_config,
            self.proof_verification_dev_mode,
        )
        .await?;

        Ok(Output {
            system_wallets_resource: ViaSystemWalletsResource::from(wallets),
        })
    }
}
