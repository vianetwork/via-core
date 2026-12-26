use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use bitcoin::{Address, BlockHash, Network, OutPoint, Transaction, TxOut, Txid};
use bitcoincore_rpc::json::{EstimateMode, GetBlockStatsResult};
use futures::future::join_all;
use tracing::{debug, error, instrument};
use zksync_config::configs::via_btc_client::ViaBtcClientConfig;
use zksync_types::btc_block::ScanCheckpoint;

mod chain;
mod detector;
pub use detector::{reorg_window_start, DetectorWindow, HeaderUpdate};
pub use via_reorg::{ForkError, ROLLBACK_SEARCH_LIMIT};
pub(crate) use chain::Branch;
pub use chain::{ActiveCheckpoint, CheckpointStatus};
mod fee_limits;
mod rpc_client;

use crate::{
    client::{fee_limits::FeeRateLimits, rpc_client::BitcoinRpcClient},
    metrics::{RpcMethodLabel, METRICS},
    traits::{BitcoinOps, BitcoinRpc},
    types::{BitcoinClientResult, BitcoinError, BitcoinNetwork, NodeAuth},
};

#[derive(Debug, Clone)]
pub struct BitcoinClient {
    rpc: Arc<dyn BitcoinRpc>,
    pub config: ViaBtcClientConfig,
    links: Arc<std::sync::Mutex<Option<Arc<chain::SavedPath>>>>,
}

impl BitcoinClient {
    #[instrument(skip(auth, rpc_url), target = "bitcoin_client")]
    pub fn new(
        rpc_url: &str,
        auth: NodeAuth,
        config: ViaBtcClientConfig,
    ) -> BitcoinClientResult<Self>
    where
        Self: Sized,
    {
        Self::new_with_component(rpc_url, auth, config, "client")
    }

    #[instrument(skip(auth, rpc_url), target = "bitcoin_client")]
    pub fn new_with_component(
        rpc_url: &str,
        auth: NodeAuth,
        config: ViaBtcClientConfig,
        component: &'static str,
    ) -> BitcoinClientResult<Self> {
        debug!("Creating new BitcoinClient");
        let rpc = BitcoinRpcClient::new(rpc_url, auth, component)?;
        Ok(Self {
            rpc: Arc::new(rpc),
            links: Arc::default(),
            config,
        })
    }

    async fn fetch_hashes(
        &self,
        range: std::ops::RangeInclusive<i64>,
        concurrency: usize,
        observe: impl Fn(i64, BlockHash) + Sync,
    ) -> anyhow::Result<Vec<(i64, BlockHash)>> {
        use futures::{stream, StreamExt, TryStreamExt};

        let observe = &observe;
        stream::iter(range.clone())
            .map(|height| async move {
                let hash = self.rpc.get_block_hash(height as u64).await.with_context(|| {
                    format!("Failed to fetch canonical block at height {height}")
                })?;
                // Record each reply before an earlier error can discard the buffered results.
                observe(height, hash);
                Ok::<_, anyhow::Error>((height, hash))
            })
            .buffered(concurrency)
            .try_collect()
            .await
            .with_context(|| format!("Failed to fetch canonical L1 block window {range:?}"))
    }
}

#[async_trait]
impl BitcoinOps for BitcoinClient {
    #[instrument(skip(self), target = "bitcoin_client")]
    async fn get_balance(&self, address: &Address) -> BitcoinClientResult<u128> {
        debug!("Getting balance");
        match self.config.network() {
            BitcoinNetwork::Regtest => {
                let balance = self.rpc.get_balance_scan(address).await?;
                Ok(balance as u128)
            }
            _ => {
                let balance = self.rpc.get_balance(address).await?;
                Ok(balance as u128)
            }
        }
    }

    #[instrument(skip(self, signed_transaction), target = "bitcoin_client")]
    async fn broadcast_signed_transaction(
        &self,
        signed_transaction: &str,
    ) -> BitcoinClientResult<Txid> {
        debug!("Broadcasting signed transaction");
        let txid = self.rpc.send_raw_transaction(signed_transaction).await?;
        Ok(txid)
    }

    // The address should be imported to the node
    // bitcoin-cli createwallet "watch-only" true
    // bitcoin-cli getdescriptorinfo "addr(p2wpkh address)"
    // bitcoin-cli importdescriptors '[{"desc": "addr(p2wpkh address)", "timestamp": "now", "range": 1000, "watchonly": true, "label": "watch-only"}]'
    #[instrument(skip(self), target = "bitcoin_client")]
    async fn fetch_utxos(&self, address: &Address) -> BitcoinClientResult<Vec<(OutPoint, TxOut)>> {
        debug!("Fetching UTXOs");
        let outpoints = match self.config.network() {
            Network::Regtest => self.rpc.list_unspent(address).await?,
            _ => self.rpc.list_unspent_based_on_node_wallet(address).await?,
        };
        let mut utxos = Vec::with_capacity(outpoints.len());

        for outpoint in outpoints {
            debug!("Fetching transaction for outpoint");
            let tx = self.rpc.get_transaction(&outpoint.txid).await?;
            let txout = tx.output.get(outpoint.vout as usize).ok_or_else(|| {
                error!("Invalid outpoint");
                BitcoinError::InvalidOutpoint(outpoint.to_string())
            })?;
            utxos.push((outpoint, txout.clone()));
        }

        Ok(utxos)
    }

    #[instrument(skip(self), target = "bitcoin_client")]
    async fn check_tx_confirmation(&self, txid: &Txid, conf_num: u32) -> BitcoinClientResult<bool> {
        debug!("Checking transaction confirmation");
        let tx_info = self.rpc.get_raw_transaction_info(txid).await?;

        if tx_info.txid != *txid || tx_info.in_active_chain == Some(false) {
            return Err(BitcoinError::InvalidTransaction(format!(
                "No active Bitcoin transaction for {txid}"
            )));
        }
        match (tx_info.blockhash, tx_info.confirmations) {
            (None, None) => Ok(false),
            (Some(_), Some(depth)) if depth > 0 => Ok(depth >= conf_num),
            // A transaction in an inactive block can have zero confirmations.
            _ => Err(BitcoinError::InvalidTransaction(format!(
                "Unconfirmed Bitcoin block for {txid}"
            ))),
        }
    }

    #[instrument(skip(self), target = "bitcoin_client")]
    async fn fetch_block_height(&self) -> BitcoinClientResult<u64> {
        debug!("Fetching block height");
        let height = self.rpc.get_block_count().await?;
        Ok(height)
    }

    async fn verified_tip(&self, checkpoint: ScanCheckpoint) -> anyhow::Result<u64> {
        match self.check_checkpoint(checkpoint).await? {
            CheckpointStatus::Active(start) => Ok(start.tip.into()),
            CheckpointStatus::Replaced(block) => Err(block.replaced()),
        }
    }

    #[instrument(skip(self), target = "bitcoin_client")]
    async fn get_fee_rate(&self, conf_target: u16) -> BitcoinClientResult<u64> {
        debug!("Estimating fee rate");
        let mut fee_rate_sat_kb: Option<u64> = None;

        if self.config.use_rpc_for_fee_rate() {
            let estimation_result = self
                .rpc
                .estimate_smart_fee(conf_target, Some(EstimateMode::Economical))
                .await;

            fee_rate_sat_kb = match estimation_result {
                Ok(estimation) => {
                    if let Some(fee_rate) = estimation.fee_rate {
                        Some(fee_rate.to_sat())
                    } else {
                        error!(
                            "RPC fee estimate missing value: {}",
                            estimation
                                .errors
                                .map(|e| e.join(", "))
                                .unwrap_or_else(|| "Unknown error".to_string())
                        );
                        None
                    }
                }
                Err(err) => {
                    METRICS.rpc_errors[&RpcMethodLabel {
                        method: "rpc_estimate_smart_fee".into(),
                    }]
                        .inc();
                    error!("Failed to estimate smart fee via RPC: {:?}", err);
                    None
                }
            };
        }

        // Fallback to external APIs if RPC failed or returned no fee
        if fee_rate_sat_kb.is_none() {
            let client = reqwest::Client::new();

            for (api_url, fee_target_key) in self
                .config
                .external_apis
                .iter()
                .zip(self.config.fee_strategies.iter())
            {
                match client.get(api_url).send().await {
                    Ok(resp) => match resp.json::<serde_json::Value>().await {
                        Ok(json) => {
                            if let Some(fee_rate_vb) =
                                json.get(fee_target_key).and_then(|v| v.as_f64())
                            {
                                fee_rate_sat_kb = Some((fee_rate_vb * 1000.0).round() as u64);
                                debug!(
                                    "Fee rate from API {} [{}]: {} sat/vB",
                                    api_url, fee_target_key, fee_rate_vb
                                );
                                break;
                            } else {
                                error!("Missing '{}' in response from {}", fee_target_key, api_url);
                            }
                        }
                        Err(e) => {
                            error!("Failed to parse JSON from {}: {:?}", api_url, e);
                        }
                    },
                    Err(e) => {
                        METRICS.rpc_errors[&RpcMethodLabel {
                            method: "estimate_smart_fee".into(),
                        }]
                            .inc();
                        error!("Failed to fetch from {}: {:?}", api_url, e);
                    }
                }
            }
        }

        // If no fee estimate was obtained
        let mut fee_rate_sat_kb = fee_rate_sat_kb.ok_or_else(|| {
            BitcoinError::FeeEstimationFailed("All fee estimation methods failed".into())
        })?;

        // Add a small buffer to avoid precision loss
        fee_rate_sat_kb += 1000;

        // Get mempool minimum fee
        let mempool_info = self.rpc.get_mempool_info().await?;
        let mempool_min_fee_sat_kb = mempool_info.mempool_min_fee.to_sat();
        fee_rate_sat_kb = std::cmp::max(fee_rate_sat_kb, mempool_min_fee_sat_kb);

        // Convert to sat/vB
        let fee_rate_sat_vb = fee_rate_sat_kb.checked_div(1000).ok_or_else(|| {
            BitcoinError::FeeEstimationFailed("Failed to convert sat/kB to sat/vB".into())
        })?;

        // Apply network-specific caps
        let limits = FeeRateLimits::from_network(self.config.network());
        let capped = std::cmp::min(fee_rate_sat_vb, limits.max_fee_rate());
        let final_rate = std::cmp::max(capped, limits.min_fee_rate());

        debug!("Final fee rate used: {} sat/vB", final_rate);
        Ok(final_rate)
    }

    fn get_network(&self) -> BitcoinNetwork {
        self.config.network()
    }

    #[instrument(skip(self), target = "bitcoin_client")]
    async fn get_transaction(&self, txid: &Txid) -> BitcoinClientResult<Transaction> {
        debug!("Getting transaction");
        self.rpc.get_transaction(txid).await
    }

    #[instrument(skip(self), target = "bitcoin_client")]
    async fn get_block_stats(&self, height: u64) -> BitcoinClientResult<GetBlockStatsResult> {
        self.rpc.get_block_stats(height).await
    }

    /// Retrieve the "fee_history" for the Bitcoin blockchain between provided blocks 'from_block_height' and 'to_block_height'.
    #[instrument(skip(self), target = "bitcoin_client")]
    async fn get_fee_history(
        &self,
        from_block_height: usize,
        to_block_height: usize,
    ) -> BitcoinClientResult<Vec<u64>> {
        debug!("Fetching blocks fee history");

        let mut fetch_blocks_futures = Vec::new();
        for block_height in from_block_height..to_block_height {
            fetch_blocks_futures.push(self.get_block_stats(block_height as u64));
        }

        let blocks = join_all(fetch_blocks_futures).await;
        let mut fee_history: Vec<u64> = Vec::new();

        for block_result in blocks {
            match block_result {
                Ok(block) => {
                    fee_history.push(std::cmp::max(block.min_fee_rate.to_sat(), 1));
                }
                Err(err) => {
                    return BitcoinClientResult::Err(err.clone());
                }
            }
        }
        Ok(fee_history)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bitcoin::{absolute::LockTime, hashes::Hash, transaction::Version, Amount, Block, Wtxid};
    use bitcoincore_rpc::{
        json::{EstimateSmartFeeResult, GetMempoolInfoResult, GetRawTransactionResult},
    };
    use mockall::{mock, predicate::*};

    use super::*;
    use crate::types::BitcoinRpcResult;

    mock! {
        #[derive(Debug)]
        BitcoinRpc {}
        #[async_trait]
        impl BitcoinRpc for BitcoinRpc {
            async fn get_balance(&self, address: &Address) -> BitcoinClientResult<u64>;
            async fn get_balance_scan(&self, address: &Address) -> BitcoinClientResult<u64>;
            async fn send_raw_transaction(&self, tx_hex: &str) -> BitcoinClientResult<Txid>;
            async fn list_unspent_based_on_node_wallet(&self, address: &Address) -> BitcoinClientResult<Vec<OutPoint>>;
            async fn list_unspent(&self, address: &Address) -> BitcoinClientResult<Vec<OutPoint>>;
            async fn get_transaction(&self, txid: &Txid) -> BitcoinClientResult<Transaction>;
            async fn get_block_count(&self) -> BitcoinClientResult<u64>;
            fn get_block_hash<'life0, 'async_trait>(
                &'life0 self,
                height: u64,
            ) -> futures::future::BoxFuture<'static, BitcoinClientResult<BlockHash>>
            where
                'life0: 'async_trait,
                Self: 'async_trait;
            async fn get_block_header_info(&self, hash: &BlockHash) -> BitcoinRpcResult<bitcoincore_rpc::json::GetBlockHeaderResult>;
            async fn get_block_by_hash(&self, block_hash: &BlockHash) -> BitcoinClientResult<Block>;
            async fn get_raw_transaction_info(&self, txid: &Txid) -> BitcoinClientResult<GetRawTransactionResult>;
            async fn estimate_smart_fee(&self, conf_target: u16, estimate_mode: Option<EstimateMode>) -> BitcoinClientResult<EstimateSmartFeeResult>;
            async fn get_block_stats(&self, height: u64) -> BitcoinClientResult<GetBlockStatsResult>;
            async fn get_mempool_info(&self) -> BitcoinRpcResult<GetMempoolInfoResult>;
        }
    }

    fn get_client_with_mock(mock_bitcoin_rpc: MockBitcoinRpc) -> BitcoinClient {
        BitcoinClient {
            rpc: Arc::new(mock_bitcoin_rpc),
            links: Arc::default(),
            config: ViaBtcClientConfig::for_tests(),
        }
    }

    fn hash_only_rpc() -> MockBitcoinRpc {
        let mut rpc = MockBitcoinRpc::new();
        rpc.expect_get_block_by_hash().never();
        rpc
    }

    #[tokio::test]
    async fn block_window_fetches_only_hashes_and_keeps_height_order() {
        let later_started = Arc::new(tokio::sync::Notify::new());
        let mut rpc = hash_only_rpc();
        rpc.expect_get_block_hash().times(3).returning(move |height| {
            let later_started = later_started.clone();
            Box::pin(async move {
                if height == 100 {
                    later_started.notified().await;
                } else {
                    later_started.notify_one();
                }
                Ok(BlockHash::from_byte_array([height as u8; 32]))
            })
        });
        let client = get_client_with_mock(rpc);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.fetch_hashes(100..=102, 3, |_, _| {}),
        )
        .await
        .expect("hash window must make progress")
        .unwrap();
        assert_eq!(
            result,
            vec![
                (100, BlockHash::from_byte_array([100; 32])),
                (101, BlockHash::from_byte_array([101; 32])),
                (102, BlockHash::from_byte_array([102; 32])),
            ]
        );
    }

    #[tokio::test]
    async fn block_window_stops_at_ordered_error_while_later_fetch_is_pending() {
        let later_started = Arc::new(tokio::sync::Notify::new());
        let (later_sender, mut later_dropped) = tokio::sync::oneshot::channel::<()>();
        let mut later_sender = Some(later_sender);
        let mut rpc = hash_only_rpc();
        rpc.expect_get_block_hash().times(3).returning(move |height| {
            let later_started = later_started.clone();
            match height {
                100 => Box::pin(async { Ok(BlockHash::from_byte_array([100; 32])) }),
                101 => Box::pin(async move {
                    later_started.notified().await;
                    Err(BitcoinError::Rpc("height 101 failed".into()))
                }),
                102 => {
                    let sender = later_sender.take().unwrap();
                    Box::pin(async move {
                        let _sender = sender;
                        later_started.notify_one();
                        futures::future::pending().await
                    })
                }
                _ => panic!("unexpected block height {height}"),
            }
        });
        let client = get_client_with_mock(rpc);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.fetch_hashes(100..=102, 3, |_, _| {}),
        )
        .await
        .expect("ordered error must not wait for the later fetch")
        .unwrap_err();
        assert_eq!(
            error.chain().map(ToString::to_string).collect::<Vec<_>>(),
            vec![
                "Failed to fetch canonical L1 block window 100..=102",
                "Failed to fetch canonical block at height 101",
                "RPC error: height 101 failed",
            ]
        );
        assert_eq!(
            later_dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }

    #[tokio::test]
    async fn failed_window_keeps_an_already_observed_replacement_at_a_higher_height() {
        let mut saved = ScanCheckpoint::at(101, BlockHash::all_zeros());
        saved.required = Some(ScanCheckpoint::at(102, BlockHash::all_zeros()).block);
        // Both saved heights disagree. The later one replies first, then the earliest request fails.
        let ready = Arc::new([tokio::sync::Notify::new(), tokio::sync::Notify::new()]);
        let mut rpc = hash_only_rpc();
        rpc.expect_get_block_hash().times(3).returning(move |height| {
            let ready = ready.clone();
            Box::pin(async move {
                match height {
                    102 => ready[1].notify_one(),
                    101 => {
                        ready[1].notified().await;
                        ready[0].notify_one();
                    }
                    _ => {
                        ready[0].notified().await;
                        return Err(BitcoinError::Rpc("height 100 failed".into()));
                    }
                }
                Ok(BlockHash::from_byte_array([1; 32]))
            })
        });
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            DetectorWindow::default().check(
                &get_client_with_mock(rpc),
                &zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig::for_tests(),
                100..=102,
                &[],
                Some(saved),
            ),
        )
        .await
        .expect("the higher reply must be able to finish first")
        .err()
        .expect("the failed window cannot supply headers");
        assert_eq!(
            error.downcast_ref::<zksync_types::btc_block::ReplacedBlock>().unwrap().0,
            saved.block
        );
        assert!(format!("{error:#}").contains("height 100 failed"));
    }

    #[tokio::test]
    async fn test_get_balance() {
        let mut mock_rpc = MockBitcoinRpc::new();
        mock_rpc.expect_get_balance_scan().return_once(|_| Ok(1000000));

        let client = get_client_with_mock(mock_rpc);
        let address = Address::from_str("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq")
            .unwrap()
            .require_network(BitcoinNetwork::Bitcoin)
            .unwrap();
        let balance = client.get_balance(&address).await.unwrap();
        assert_eq!(balance, 1000000);
    }

    #[tokio::test]
    async fn test_broadcast_signed_transaction() {
        let mut mock_rpc = MockBitcoinRpc::new();
        let expected_txid =
            Txid::from_str("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap();
        mock_rpc
            .expect_send_raw_transaction()
            .return_once(move |_| Ok(expected_txid));

        let client = get_client_with_mock(mock_rpc);

        let txid = client
            .broadcast_signed_transaction("dummy_hex")
            .await
            .unwrap();
        assert_eq!(txid, expected_txid);
    }

    #[tokio::test]
    async fn test_fetch_utxos() {
        let mut mock_rpc = MockBitcoinRpc::new();
        let outpoint = OutPoint {
            txid: Txid::all_zeros(),
            vout: 0,
        };
        mock_rpc
            .expect_list_unspent()
            .return_once(move |_| Ok(vec![outpoint]));
        mock_rpc.expect_get_transaction().return_once(|_| {
            Ok(Transaction {
                version: Version::TWO,
                lock_time: LockTime::from_height(0u32).unwrap(),
                input: vec![],
                output: vec![TxOut {
                    value: Amount::from_sat(50000),
                    script_pubkey: Default::default(),
                }],
            })
        });

        let client = get_client_with_mock(mock_rpc);

        let address = Address::from_str("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq")
            .unwrap()
            .require_network(BitcoinNetwork::Bitcoin)
            .unwrap();
        let utxos = client.fetch_utxos(&address).await.unwrap();
        assert_eq!(utxos.len(), 1);
        assert_eq!(utxos[0].0, outpoint);
        assert_eq!(utxos[0].1.value.to_sat(), 50000);
    }

    #[tokio::test]
    async fn only_an_active_inclusion_can_confirm_even_at_zero_configured_depth() {
        let txid = Txid::all_zeros();
        let block = Some(BlockHash::all_zeros());
        for (hash, confirmations, active, required, expected) in [
            (None, None, None, 0, Some(false)),
            (block, Some(0), None, 0, None),
            (block, Some(1), Some(false), 0, None),
            (None, Some(3), None, 0, None),
            (block, Some(1), None, 0, Some(true)),
            (block, Some(1), None, 2, Some(false)),
            (block, Some(2), Some(true), 2, Some(true)),
        ] {
            let mut rpc = MockBitcoinRpc::new();
            rpc.expect_get_raw_transaction_info().return_once(move |_| {
                Ok(GetRawTransactionResult {
                    in_active_chain: active,
                    hex: vec![],
                    txid,
                    hash: Wtxid::all_zeros(),
                    size: 0,
                    vsize: 0,
                    version: 0,
                    locktime: 0,
                    vin: vec![],
                    vout: vec![],
                    blockhash: hash,
                    confirmations,
                    time: None,
                    blocktime: None,
                })
            });
            let client = get_client_with_mock(rpc);
            assert_eq!(client.check_tx_confirmation(&txid, required).await.ok(), expected);
        }
    }

    #[tokio::test]
    async fn test_fetch_block_height() {
        let mut mock_rpc = MockBitcoinRpc::new();
        mock_rpc.expect_get_block_count().return_once(|| Ok(654321));

        let client = get_client_with_mock(mock_rpc);

        let height = client.fetch_block_height().await.unwrap();
        assert_eq!(height, 654321);
    }

    #[tokio::test]
    async fn test_get_fee_rate() {
        for (mempool_min_fee, expected_rate) in [(1000, 2), (5000, 5)] {
            let mut mock_rpc = MockBitcoinRpc::new();
            mock_rpc.expect_estimate_smart_fee().return_once(|_, _| {
                Ok(EstimateSmartFeeResult {
                    fee_rate: Some(Amount::from_sat(1000)),
                    errors: None,
                    blocks: 0,
                })
            });
            mock_rpc.expect_get_mempool_info().return_once(move || {
                Ok(GetMempoolInfoResult {
                    loaded: Some(true),
                    size: 0,
                    bytes: 0,
                    usage: 0,
                    total_fee: None,
                    max_mempool: 0,
                    mempool_min_fee: Amount::from_sat(mempool_min_fee),
                    min_relay_tx_fee: Amount::ZERO,
                    incremental_relay_fee: None,
                    unbroadcast_count: None,
                    full_rbf: None,
                })
            });

            let client = get_client_with_mock(mock_rpc);
            assert_eq!(client.get_fee_rate(6).await.unwrap(), expected_rate);
        }
    }
}
