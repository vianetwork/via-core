use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use bitcoin::{absolute, hashes::Hash, BlockHash, Transaction};
use via_btc_client::{client::BitcoinClient, indexer::BitcoinInscriptionIndexer};
use via_test_utils::{bitcoin_chain, bitcoin_rpc::BitcoinRpcServer};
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

type FetchBarrier = (tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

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
    fetch_barrier: Arc<Mutex<Option<FetchBarrier>>>,
    _server: BitcoinRpcServer,
    wallets: SystemWallets,
}

fn batch_proof(
    chain: &mut bitcoin_chain::Chain,
    number: u32,
    hash: H256,
    parent: H256,
    nonce: u32,
) -> Transaction {
    use via_btc_client::types::{L1_BATCH_DA_REFERENCE_MSG, PROOF_DA_REFERENCE_MSG};

    let mut batch = bitcoin_chain::inscription(
        L1_BATCH_DA_REFERENCE_MSG.as_bytes(),
        vec![
            hash.as_bytes().to_vec(),
            number.to_be_bytes().to_vec(),
            b"fixture".to_vec(),
            format!("batch-{number}-{hash}").into_bytes(),
            parent.as_bytes().to_vec(),
        ],
    );
    batch.lock_time = absolute::LockTime::from_consensus(chain.transactions.len() as u32 + 1);
    let txid = batch.compute_txid();
    chain.transactions.insert(txid.to_string(), batch);
    let mut proof = bitcoin_chain::inscription(
        PROOF_DA_REFERENCE_MSG.as_bytes(),
        vec![
            txid.to_byte_array().to_vec(),
            b"fixture".to_vec(),
            format!("proof-{number}-{hash}").into_bytes(),
        ],
    );
    proof.lock_time = absolute::LockTime::from_consensus(nonce);
    proof
}

impl BitcoinFixture {
    fn new() -> anyhow::Result<Self> {
        let mut chain = bitcoin_chain::Chain::default();
        chain.block(1, 0, vec![]);
        let chain = Arc::new(Mutex::new(chain));
        let requests = Arc::new(AtomicUsize::new(0));
        let fetch_barrier = Arc::new(Mutex::new(None::<FetchBarrier>));
        let server = {
            let chain = chain.clone();
            let requests = requests.clone();
            let fetch_barrier = fetch_barrier.clone();
            BitcoinRpcServer::new(Some(Duration::from_secs(5)), false, move |_, request| {
                requests.fetch_add(1, Ordering::SeqCst);
                if request["method"] == "getblock" {
                    let barrier = fetch_barrier.lock().unwrap().take();
                    if let Some((entered, release)) = barrier {
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(20)).unwrap();
                    }
                }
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
            fetch_barrier,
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
        let client = self.client.clone();
        let indexer = BitcoinInscriptionIndexer::new(client, Arc::new(self.wallets.clone()));
        let mut config = ViaBtcWatchConfig::for_tests();
        config.block_confirmations = 0;
        VerifierBtcWatch::new(config, indexer, pool)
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
        self.sync_headers(storage).await
    }

    async fn sync_headers(&self, storage: &mut Connection<'_, Verifier>) -> anyhow::Result<()> {
        let blocks = self.chain.lock().unwrap().canonical.clone();
        for (height, hash) in blocks {
            storage.via_l1_block_dal().insert_l1_block(i64::from(height), hash.to_string()).await?;
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_wallet_stops_reconciliation_after_checkpoint_verification() -> anyhow::Result<()> {
    use via_test_utils::utils::test_wallets;

    let mut chain = bitcoin_chain::Chain::default();
    let hash = chain.block(1, 0, vec![]);
    let saved = chain.checkpoint(1);
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        assert_eq!(request["method"], "getblockheader");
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
        storage.via_l1_block_dal().insert_l1_block(1, hash.to_string()).await?;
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
        assert_eq!(requests.swap(0, Ordering::SeqCst), 1);
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    }
    Ok(())
}
