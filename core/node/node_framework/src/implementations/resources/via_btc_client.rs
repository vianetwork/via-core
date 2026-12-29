use std::sync::Arc;

use via_btc_client::client::BitcoinClient;

use crate::Resource;

#[derive(Debug, Clone)]
pub struct BtcClientResource {
    pub default: Arc<BitcoinClient>,
    pub btc_sender: Option<Arc<BitcoinClient>>,
    pub sender_observer: Option<Arc<BitcoinClient>>,
    pub verifier: Option<Arc<BitcoinClient>>,
    pub bridge: Option<Arc<BitcoinClient>>,
}

impl BtcClientResource {
    pub fn new(default: Arc<BitcoinClient>) -> Self {
        Self {
            default,
            btc_sender: None,
            sender_observer: None,
            verifier: None,
            bridge: None,
        }
    }

    pub fn with_btc_sender(self, btc_client: Arc<BitcoinClient>) -> Self {
        Self {
            btc_sender: Some(btc_client),
            ..self
        }
    }

    pub fn with_verifier(self, btc_client: Arc<BitcoinClient>) -> Self {
        Self {
            verifier: Some(btc_client),
            ..self
        }
    }

    pub fn with_bridge(self, btc_client: Arc<BitcoinClient>) -> Self {
        Self {
            bridge: Some(btc_client),
            ..self
        }
    }
}

impl Resource for BtcClientResource {
    fn name() -> String {
        "btc_client_resource".into()
    }
}
