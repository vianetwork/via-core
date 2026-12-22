use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};

use bitcoin::{key::rand, ScriptBuf, TxOut};
use rand::Rng;
use tokio::time::sleep;
use via_btc_client::{
    client::BitcoinClient,
    indexer::{BitcoinInscriptionIndexer, MessageParser},
    inscriber::{
        test_utils::{get_mock_inscriber_and_conditions, MockBitcoinOpsConfig},
        Inscriber,
    },
    traits::BitcoinOps,
    types::{
        BitcoinAddress,
        BitcoinSecp256k1::hashes::{
            hex::{Case, DisplayHex},
            Hash,
        },
        BitcoinTxid, FullInscriptionMessage, InscriptionMessage, L1BatchDAReferenceInput, NodeAuth,
        ProofDAReferenceInput, UpdateBridgeProposalInput,
    },
};
use crate::{
    bitcoin_chain::{regtest_client, Chain},
    bitcoin_rpc::BitcoinRpcServer,
};
use zksync_config::configs::via_btc_client::ViaBtcClientConfig;
use zksync_types::{
    protocol_version::{ProtocolSemanticVersion, VersionPatch},
    via_bootstrap::BootstrapState,
    via_wallet::SystemWallets,
    BitcoinNetwork, L1BatchNumber, ProtocolVersionId, H256,
};

const RPC_URL: &str = "http://0.0.0.0:18443";
const RPC_USERNAME: &str = "rpcuser";
const RPC_PASSWORD: &str = "rpcpassword";
const NETWORK: BitcoinNetwork = BitcoinNetwork::Regtest;

/// Init a BTC client
pub fn test_bitcoin_client() -> BitcoinClient {
    BitcoinClient::new(
        RPC_URL,
        NodeAuth::UserPass(RPC_USERNAME.into(), RPC_PASSWORD.into()),
        ViaBtcClientConfig {
            network: NETWORK.to_string(),
            external_apis: vec!["https://mempool.space/testnet/api/v1/fees/recommended".into()],
            fee_strategies: vec!["fastestFee".into()],
            use_rpc_for_fee_rate: None,
        },
    )
    .unwrap()
}

/// Return the sequencer address and PK
pub fn test_sequencer_wallet() -> (BitcoinAddress, String) {
    (
        BitcoinAddress::from_str(&"bcrt1qx2lk0unukm80qmepjp49hwf9z6xnz0s73k9j56")
            .unwrap()
            .assume_checked(),
        "cVZduZu265sWeAqFYygoDEE1FZ7wV9rpW5qdqjRkUehjaUMWLT1R".into(),
    )
}

/// Init a BTC inscriber
pub async fn test_sequencer_inscriber() -> anyhow::Result<Inscriber> {
    let (_, signer_private_key) = test_sequencer_wallet();
    Inscriber::new(Arc::new(test_bitcoin_client()), &signer_private_key, None).await
}

/// Verifier 1 address
pub fn test_verifier_add_1() -> BitcoinAddress {
    BitcoinAddress::from_str(&"bcrt1qw2mvkvm6alfhe86yf328kgvr7mupdx4vln7kpv")
        .unwrap()
        .assume_checked()
}

/// Verifier 2 address
pub fn test_verifier_add_2() -> BitcoinAddress {
    BitcoinAddress::from_str(&"bcrt1qk8mkhrmgtq24nylzyzejznfzws6d98g4kmuuh4")
        .unwrap()
        .assume_checked()
}

/// Verifier 3 address
pub fn test_verifier_add_3() -> BitcoinAddress {
    BitcoinAddress::from_str(&"bcrt1q23lgaa90s85jvtl6dsrkvn0g949cwjkwuyzwdm")
        .unwrap()
        .assume_checked()
}

pub fn test_wallets() -> SystemWallets {
    let (proposed_sequencer, _) = test_sequencer_wallet();
    SystemWallets {
        sequencer: proposed_sequencer,
        bridge: BitcoinAddress::from_str(
            &"bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq",
        )
        .unwrap()
        .assume_checked(),
        governance: BitcoinAddress::from_str(
            &"bcrt1q92gkfme6k9dkpagrkwt76etkaq29hvf02w5m38f6shs4ddpw7hzqp347zm",
        )
        .unwrap()
        .assume_checked(),
        verifiers: vec![
            test_verifier_add_1(),
            test_verifier_add_2(),
            test_verifier_add_3(),
        ],
    }
}

pub fn bootstrap_state_mock() -> BootstrapState {
    let mut sequencer_votes = HashMap::new();
    sequencer_votes.insert(test_verifier_add_1(), true);
    sequencer_votes.insert(test_verifier_add_2(), true);

    BootstrapState {
        wallets: test_wallets(),
        bootstrap_tx_id: BitcoinTxid::all_zeros(),
        starting_block_number: 1,
        bootloader_hash: H256::zero(),
        abstract_account_hash: H256::zero(),
        evm_emulator_hash: H256::zero(),
        snark_wrapper_vk_hash: H256::zero(),
        protocol_version: ProtocolSemanticVersion::new(
            ProtocolVersionId::Version28,
            VersionPatch(0),
        ),
    }
}

/// Mine all role changes under the governance wallet that opens block 1.
pub async fn wallet_update_block(
    next: &SystemWallets,
) -> anyhow::Result<(BitcoinRpcServer, Arc<BitcoinClient>)> {
    let wallets = test_wallets();
    let mut chain = Chain::default();
    let mut updates = Vec::new();
    if wallets.governance != next.governance {
        updates.push(chain.governance_update(&wallets.governance, &next.governance));
    }
    if wallets.sequencer != next.sequencer {
        let mut payload = b"VIA_PROTOCOL:SEQ\0".to_vec();
        payload.extend(next.sequencer.to_string().as_bytes());
        updates.push(chain.approval(&wallets.governance, &payload));
    }
    if wallets.bridge != next.bridge {
        let input = UpdateBridgeProposalInput {
            bridge_musig2_address: next.bridge.as_unchecked().clone(),
            verifier_p2wpkh_addresses: next
                .verifiers
                .iter()
                .map(|address| address.as_unchecked().clone())
                .collect(),
        };
        let proposal = get_mock_inscriber_and_conditions(MockBitcoinOpsConfig {
            network: Some(NETWORK),
            ..MockBitcoinOpsConfig::default()
        })
        .prepare_inscribe(&InscriptionMessage::UpdateBridgeProposal(input), None)
        .await?
        .final_reveal_tx
        .tx;
        updates.push(chain.approve_bridge(&wallets.governance, &proposal));
        updates.push(proposal);
    }
    chain.block(1, 0, updates);
    let server = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |_, req| {
        chain.answer(&req)
    })?;
    let client = regtest_client(&server.url("watcher"));
    Ok((server, client))
}

/// Returns the inscriptions and the last block hash
pub async fn create_chained_inscriptions(
    start: usize,
    end: usize,
    prev_batch_hash_opt: Option<H256>,
) -> anyhow::Result<(Vec<FullInscriptionMessage>, H256)> {
    let mut inscriber = test_sequencer_inscriber().await?;
    let client = test_bitcoin_client();
    let mut parser = MessageParser::new(NETWORK);

    let mut msgs = vec![];
    let mut prev_l1_batch_hash = H256::zero();
    if let Some(prev_batch_hash) = prev_batch_hash_opt {
        prev_l1_batch_hash = prev_batch_hash;
    }

    for i in start..(end + 1) {
        let l1_batch_hash = H256::random();
        sleep(Duration::from_millis(500)).await;

        let batch_pubdata = L1BatchDAReferenceInput {
            l1_batch_hash: l1_batch_hash.clone(),
            blob_id: H256::random().0.to_hex_string(Case::Lower),
            da_identifier: "celestia".into(),
            l1_batch_index: L1BatchNumber(i as u32),
            prev_l1_batch_hash: prev_l1_batch_hash.clone(),
        };

        prev_l1_batch_hash = l1_batch_hash;

        let result = inscriber
            .inscribe(InscriptionMessage::L1BatchDAReference(
                batch_pubdata.clone(),
            ))
            .await?;

        sleep(Duration::from_millis(500)).await;

        let batch_proof = ProofDAReferenceInput {
            l1_batch_reveal_txid: result.final_reveal_tx.txid,
            da_identifier: "celestia".into(),
            blob_id: H256::random().0.to_hex_string(Case::Lower),
        };

        let result = inscriber
            .inscribe(InscriptionMessage::ProofDAReference(batch_proof.clone()))
            .await?;
        sleep(Duration::from_millis(500)).await;

        let tx = client.get_transaction(&result.final_reveal_tx.txid).await?;
        msgs.extend(parser.parse_system_transaction(&tx, 0, None));
    }

    Ok((msgs, prev_l1_batch_hash))
}

pub fn test_create_indexer() -> BitcoinInscriptionIndexer {
    BitcoinInscriptionIndexer::new(Arc::new(test_bitcoin_client()), Arc::new(test_wallets()))
}

fn dummy_txout(value: u64) -> TxOut {
    TxOut {
        value: bitcoin::Amount::from_sat(value),
        script_pubkey: ScriptBuf::new(),
    }
}

pub fn generate_return_data_per_outputs(count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|_| {
            let mut rng = rand::thread_rng();
            (0..10).map(|_| rng.gen()).collect::<Vec<u8>>()
        })
        .collect()
}

pub fn generate_dummy_outputs(count: usize, value: u64) -> Vec<TxOut> {
    (0..count).map(|_| dummy_txout(value)).collect()
}
