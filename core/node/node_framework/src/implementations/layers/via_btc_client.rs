use std::sync::Arc;

use via_btc_client::client::BitcoinClient;
use zksync_config::configs::{
    via_btc_client::ViaBtcClientConfig, via_secrets::ViaL1Secrets, via_wallets::ViaWallets,
};

use crate::{
    implementations::resources::via_btc_client::BtcClientResource,
    wiring_layer::{WiringError, WiringLayer},
    IntoContext,
};

#[derive(Debug)]
pub struct BtcClientLayer {
    via_btc_client: ViaBtcClientConfig,
    secrets: ViaL1Secrets,
    wallets: ViaWallets,
    bridge_address: Option<String>,
    confirmations: Option<u32>,
    component: &'static str,
}

#[derive(Debug, IntoContext)]
#[context(crate = crate)]
pub struct Output {
    pub btc_client_resource: BtcClientResource,
}

impl BtcClientLayer {
    pub fn new(
        via_btc_client: ViaBtcClientConfig,
        secrets: ViaL1Secrets,
        wallets: ViaWallets,
        bridge_address: Option<String>,
    ) -> Self {
        Self {
            via_btc_client,
            secrets,
            wallets,
            bridge_address,
            confirmations: None,
            component: "client",
        }
    }

    /// Required for every process that acts on Bitcoin. Payment history only displays blocks.
    pub fn with_confirmations(mut self, confirmations: u32) -> Self {
        self.confirmations = Some(confirmations);
        self
    }

    pub fn with_component(mut self, component: &'static str) -> Self {
        self.component = component;
        self
    }
}

#[async_trait::async_trait]
impl WiringLayer for BtcClientLayer {
    type Input = ();
    type Output = Output;

    fn layer_name(&self) -> &'static str {
        "btc_client_layer"
    }

    async fn wire(self, _: Self::Input) -> Result<Self::Output, WiringError> {
        let base_url = || self.secrets.rpc_url.expose_str().to_string();
        let connect = |url: String| {
            let client = BitcoinClient::new_with_component(
                &url,
                self.secrets.auth_node(),
                self.via_btc_client.clone(),
                self.component,
            )
            .map_err(|err| WiringError::Internal(err.into()))?;
            Ok::<_, WiringError>(match self.confirmations {
                Some(confirmations) => client.with_confirmations(confirmations),
                None => client,
            })
        };
        let wallet_url = |wallet: String| self.via_btc_client.rpc_url(base_url(), wallet);
        let default = Arc::new(connect(base_url())?);
        let client = |wallet: String| {
            let client = connect(wallet_url(wallet))?.sharing_head_with(&default);
            Ok::<_, WiringError>(Arc::new(client))
        };
        let mut btc_client_resource = BtcClientResource::new(default.clone());
        if let Some(wallet) = self.wallets.btc_sender {
            // Sharing the head would let a slow observation delay the sender.
            btc_client_resource.sender_observer = connect(wallet_url(wallet.address.clone()))
                .map(Arc::new)
                .inspect_err(|_| tracing::warn!("Cannot initialize the inscription observer client"))
                .ok();
            btc_client_resource =
                btc_client_resource.with_btc_sender(client(wallet.address)?);
        }
        if let Some(wallet) = self.wallets.vote_operator {
            btc_client_resource = btc_client_resource.with_verifier(client(wallet.address)?);
        }
        if let Some(address) = self.bridge_address {
            btc_client_resource = btc_client_resource.with_bridge(client(address)?);
        }

        Ok(Output {
            btc_client_resource,
        })
    }
}
