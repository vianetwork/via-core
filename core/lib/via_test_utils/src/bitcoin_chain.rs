//! A Bitcoin chain that scanner tests build block by block and serve through `BitcoinRpcServer`.

use std::{collections::HashMap, sync::Arc};

use bitcoin::{
    absolute,
    consensus::encode::serialize_hex,
    hashes::Hash,
    secp256k1::{Keypair, Secp256k1, SecretKey},
    taproot::LeafVersion,
    transaction, Address, Amount, Block, BlockHash, CompressedPublicKey, Network, OutPoint,
    ScriptBuf, Transaction, TxIn, TxOut, Witness,
};
use serde_json::{json, Value};
use via_btc_client::{client::BitcoinClient, types::NodeAuth};
use zksync_config::configs::{via_btc_client::ViaBtcClientConfig, via_consensus::ViaGenesisConfig};
use zksync_types::{
    protocol_version::ProtocolSemanticVersion, via_wallet::SystemWallets, ProtocolVersionId,
};

use crate::inscription::inscription_script;

/// Key `[seed; 32]`: key 1 owns fixture wallets and inscription keys.
pub fn keypair(seed: u8) -> Keypair {
    Keypair::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&[seed; 32]).unwrap())
}

pub fn p2wpkh(seed: u8) -> Address {
    Address::p2wpkh(&CompressedPublicKey(keypair(seed).public_key()), Network::Regtest)
}

pub fn transaction(outputs: Vec<TxOut>) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn::default()],
        output: outputs,
    }
}

pub fn push(bytes: &[u8]) -> bitcoin::script::PushBytesBuf {
    bitcoin::script::PushBytesBuf::try_from(bytes.to_vec()).unwrap()
}

pub fn inscription(kind: &[u8], fields: Vec<Vec<u8>>) -> Transaction {
    let key = keypair(1);
    let (internal, _) = key.x_only_public_key();
    let script = inscription_script(internal, kind, &fields);
    let mut control = vec![LeafVersion::TapScript.to_consensus()];
    control.extend(internal.serialize());
    let mut tx = transaction(vec![]);
    tx.input[0].witness = Witness::from_slice(&[vec![0; 64], script.into_bytes(), control]);
    tx.input.push(TxIn {
        witness: Witness::from_slice(&[vec![0; 64], key.public_key().serialize().to_vec()]),
        ..TxIn::default()
    });
    tx
}

pub fn packed_version(minor: ProtocolVersionId) -> Vec<u8> {
    let version = ProtocolSemanticVersion { minor, ..ProtocolSemanticVersion::default() };
    let mut bytes = vec![0; 32];
    version.pack().to_big_endian(&mut bytes);
    bytes
}

/// Sequencer, governance and verifier share key 1.
/// Bridge is key 1's taproot address.
pub fn fixture_wallets() -> SystemWallets {
    let sender = p2wpkh(1);
    let (internal, _) = keypair(1).x_only_public_key();
    SystemWallets {
        sequencer: sender.clone(),
        governance: sender.clone(),
        verifiers: vec![sender],
        bridge: Address::p2tr(&Secp256k1::new(), internal, None, Network::Regtest),
    }
}

pub fn regtest_client(url: &str) -> Arc<BitcoinClient> {
    Arc::new(
        BitcoinClient::new(
            url,
            NodeAuth::None,
            ViaBtcClientConfig {
                network: "regtest".into(),
                external_apis: vec![],
                fee_strategies: vec![],
                use_rpc_for_fee_rate: Some(true),
            },
        )
        .unwrap(),
    )
}

/// An OP_RETURN deposit of 50_000 sat to `bridge`.
pub fn deposit(bridge: &Address) -> Transaction {
    transaction(vec![
        TxOut { value: Amount::from_sat(50_000), script_pubkey: bridge.script_pubkey() },
        TxOut { value: Amount::ZERO, script_pubkey: ScriptBuf::new_op_return(push(&[7; 20])) },
    ])
}

#[derive(Default)]
pub struct Chain {
    pub canonical: HashMap<u32, BlockHash>,
    pub blocks: HashMap<String, Block>,
    pub transactions: HashMap<String, Transaction>,
}

impl Chain {
    /// Answers the Bitcoin RPC calls a scanner makes.
    pub fn answer(&self, request: &Value) -> Value {
        match request["method"].as_str().unwrap() {
            "getblockcount" => json!(self.canonical.keys().max().unwrap()),
            "getblockhash" => {
                json!(self.canonical[&(request["params"][0].as_u64().unwrap() as u32)])
            }
            "getblock" => {
                json!(serialize_hex(&self.blocks[request["params"][0].as_str().unwrap()]))
            }
            "getrawtransaction" => {
                json!(serialize_hex(&self.transactions[request["params"][0].as_str().unwrap()]))
            }
            method => panic!("unexpected Bitcoin RPC {method}"),
        }
    }

    pub fn block(&mut self, height: u32, fork: u32, txdata: Vec<Transaction>) -> BlockHash {
        let mut block = bitcoin::blockdata::constants::genesis_block(Network::Regtest);
        block.header.nonce = height + fork;
        block.header.prev_blockhash = self
            .canonical
            .get(&height.saturating_sub(1))
            .copied()
            .unwrap_or_else(BlockHash::all_zeros);
        block.txdata = txdata;
        block.header.merkle_root =
            block.compute_merkle_root().unwrap_or_else(bitcoin::TxMerkleNode::all_zeros);
        let hash = block.block_hash();
        self.canonical.insert(height, hash);
        self.blocks.insert(hash.to_string(), block);
        hash
    }

    /// A governance OP_RETURN `payload` spending a historical output of `governance`.
    pub fn approval(&mut self, governance: &Address, payload: &[u8]) -> Transaction {
        let mut funding = transaction(vec![TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: governance.script_pubkey(),
        }]);
        funding.lock_time = absolute::LockTime::from_consensus(self.transactions.len() as u32);
        let mut approval = transaction(vec![
            TxOut { value: Amount::from_sat(90_000), script_pubkey: governance.script_pubkey() },
            TxOut { value: Amount::ZERO, script_pubkey: ScriptBuf::new_op_return(push(payload)) },
        ]);
        approval.input[0].previous_output = OutPoint { txid: funding.compute_txid(), vout: 0 };
        self.transactions.insert(funding.compute_txid().to_string(), funding);
        approval
    }

    /// `governance` hands governance to `new`.
    pub fn governance_update(&mut self, governance: &Address, new: &Address) -> Transaction {
        let mut payload = b"VIA_PROTOCOL:GOV\0".to_vec();
        payload.extend(new.to_string().as_bytes());
        self.approval(governance, &payload)
    }

    /// `governance` approves a proposal moving the bridge to `bridge` with `verifiers`.
    pub fn bridge_update(
        &mut self,
        governance: &Address,
        bridge: &Address,
        verifiers: &[Address],
    ) -> Transaction {
        let mut fields: Vec<_> =
            verifiers.iter().map(|verifier| verifier.to_string().into_bytes()).collect();
        fields.push(bridge.to_string().into_bytes());
        let mut proposal =
            inscription(via_btc_client::types::UPGRADE_BRIDGE_MSG.as_bytes(), fields);
        // Txid skips witness holding inscription: each proposal needs distinct lock time.
        proposal.lock_time = absolute::LockTime::from_consensus(self.transactions.len() as u32);
        let mut payload = b"VIA_PROTOCOL:BRI\0".to_vec();
        payload.extend(proposal.compute_txid().to_byte_array());
        self.transactions.insert(proposal.compute_txid().to_string(), proposal);
        self.approval(governance, &payload)
    }

    /// Bootstrap inscription for `wallets`, starting at block 1.
    /// Every p2wpkh role gets the sequencer address.
    pub fn bootstrap(&mut self, wallets: &SystemWallets) -> ViaGenesisConfig {
        let sender = wallets.sequencer.to_string().into_bytes();
        let tx = inscription(
            b"SystemBootstrappingMessage",
            vec![
                1_u32.to_be_bytes().to_vec(),
                packed_version(ProtocolVersionId::Version27),
                vec![1; 32],
                vec![2; 32],
                vec![3; 32],
                vec![4; 32],
                sender.clone(),
                sender.clone(),
                wallets.bridge.to_string().into_bytes(),
                sender,
            ],
        );
        let txid = tx.compute_txid();
        self.transactions.insert(txid.to_string(), tx);
        ViaGenesisConfig { bootstrap_txids: vec![txid.to_string()] }
    }
}
