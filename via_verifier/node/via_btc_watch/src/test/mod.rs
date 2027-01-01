use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use bitcoin::BlockHash;
use via_btc_client::{client::BitcoinClient, indexer::BitcoinInscriptionIndexer};
use via_test_utils::{
    bitcoin_chain::{self, batch_proof},
    bitcoin_rpc::BitcoinRpcServer,
};
use via_verifier_dal::{Connection, ConnectionPool, Verifier, VerifierDal};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::{
    btc_block::ScanCheckpoint,
    via_wallet::{SystemWallets, SystemWalletsDetails},
    H256,
};

use crate::VerifierBtcWatch;

mod checkpoint;
mod verifier;

async fn seed_wallets(
    storage: &mut Connection<'_, Verifier>,
    wallets: &SystemWallets,
    checkpoint: ScanCheckpoint,
) -> anyhow::Result<()> {
    let details = SystemWalletsDetails::try_from(wallets.clone())?;
    storage.via_indexer_dal().insert_wallets(&details, 1).await?;
    storage.via_indexer_dal().init_checkpoint("via_btc_watch", checkpoint).await?;
    Ok(())
}

struct BitcoinFixture {
    client: Arc<BitcoinClient>,
    chain: Arc<Mutex<bitcoin_chain::Chain>>,
    payment_hash: Option<BlockHash>,
    requests: Arc<AtomicUsize>,
    _server: BitcoinRpcServer,
    wallets: SystemWallets,
}

impl BitcoinFixture {
    fn new() -> anyhow::Result<Self> {
        let mut chain = bitcoin_chain::Chain::default();
        chain.block(1, 0, vec![]);
        let chain = Arc::new(Mutex::new(chain));
        let requests = Arc::new(AtomicUsize::new(0));
        let server = {
            let chain = chain.clone();
            let requests = requests.clone();
            BitcoinRpcServer::new(Some(Duration::from_secs(5)), false, move |_, request| {
                requests.fetch_add(1, Ordering::SeqCst);
                chain.lock().unwrap().answer(&request)
            })?
        };
        let client = bitcoin_chain::regtest_client(&server.url("watcher"));
        let wallets = bitcoin_chain::fixture_wallets();
        Ok(Self {
            client,
            chain,
            payment_hash: None,
            requests,
            _server: server,
            wallets,
        })
    }

    fn add_block(&self, height: u32, proof: Option<(u32, H256, H256)>) -> BlockHash {
        let mut chain = self.chain.lock().unwrap();
        let txdata = proof
            .map(|(number, hash, parent)| {
                vec![batch_proof(&mut chain, number, hash, parent, height)]
            })
            .unwrap_or_default();
        chain.block(height, 0, txdata)
    }

    fn watcher(&self, pool: ConnectionPool<Verifier>) -> anyhow::Result<VerifierBtcWatch> {
        self.watcher_behind(pool, 0)
    }

    fn watcher_behind(
        &self,
        pool: ConnectionPool<Verifier>,
        confirmations: u32,
    ) -> anyhow::Result<VerifierBtcWatch> {
        let client = (*self.client).clone().with_confirmations(confirmations);
        let indexer =
            BitcoinInscriptionIndexer::new(Arc::new(client), Arc::new(self.wallets.clone()));
        VerifierBtcWatch::new(ViaBtcWatchConfig::for_tests(), indexer, pool)
    }

    async fn seeded_store(
        &self,
        cursor: u32,
    ) -> anyhow::Result<(ConnectionPool<Verifier>, Connection<'static, Verifier>)> {
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        self.seed(&mut storage, cursor).await?;
        Ok((pool, storage))
    }

    async fn seed(
        &self,
        storage: &mut Connection<'_, Verifier>,
        cursor: u32,
    ) -> anyhow::Result<()> {
        let saved = self.chain.lock().unwrap().checkpoint(cursor);
        seed_wallets(storage, &self.wallets, saved).await?;
        storage.via_l1_block_dal().save_l1_blocks(&[saved.block]).await?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_wallet_stops_reconciliation_after_checkpoint_verification() -> anyhow::Result<()> {
    use via_test_utils::utils::test_wallets;

    let mut chain = bitcoin_chain::Chain::default();
    chain.block(1, 0, vec![]);
    let saved = chain.checkpoint(1);
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        assert_ne!(request["method"], "getblock");
        count.fetch_add(1, Ordering::SeqCst);
        chain.answer(&request)
    })?;
    let client = bitcoin_chain::regtest_client(&server.url("verifier"));
    for initialized in [false, true] {
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        let mut wallets = test_wallets();
        let original = wallets.bridge.clone();
        if initialized {
            storage.via_withdrawal_dal().verify_withdrawal_wallet(original.script_pubkey().as_bytes()).await?;
        }
        wallets.bridge = wallets.governance.clone();
        let fulfillment_wallet = if initialized { wallets.bridge.clone() } else { original };
        storage.via_indexer_dal().insert_wallets(&SystemWalletsDetails::try_from(wallets.clone())?, 1).await?;
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        storage.via_l1_block_dal().save_l1_blocks(&[saved.block]).await?;
        let indexer = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(wallets));
        let mut watcher =
            crate::VerifierBtcWatch::new(ViaBtcWatchConfig::for_tests(), indexer, pool.clone())?
                .with_withdrawal_fulfillment(
                    via_musig2::types::TransactionBuilderConfig::withdrawal(fulfillment_wallet),
                    1,
                )?;
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), watcher.loop_iteration(&mut storage)).await;
        assert!(result?.is_err(), "a rotated wallet must stop the watcher");
        assert_ne!(requests.swap(0, Ordering::SeqCst), 0);
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    }
    Ok(())
}
