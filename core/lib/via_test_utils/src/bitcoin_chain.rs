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
    blocks: HashMap<BlockHash, (u32, Block)>,
    pub transactions: HashMap<String, Transaction>,
}

impl Chain {
    pub fn block_by_hash(&self, hash: BlockHash) -> &Block {
        &self.blocks[&hash].1
    }

    /// Answers the Bitcoin RPC calls a scanner makes.
    pub fn answer(&self, request: &Value) -> Value {
        match request["method"].as_str().unwrap() {
            "getblockcount" => json!(self.canonical.keys().max().unwrap()),
            "getblockhash" => {
                json!(self.canonical[&(request["params"][0].as_u64().unwrap() as u32)])
            }
            method @ ("getblock" | "getblockheader") => {
                let hash: BlockHash = request["params"][0].as_str().unwrap().parse().unwrap();
                let (height, block) = &self.blocks[&hash];
                if method == "getblock" {
                    return json!(serialize_hex(block));
                }
                let confirmations = if self.canonical.get(height) == Some(&hash) {
                    i64::from(self.canonical.keys().max().unwrap() - height + 1)
                } else {
                    -1
                };
                json!({
                    "hash": hash, "height": height, "confirmations": confirmations,
                    "previousblockhash": block.header.prev_blockhash,
                    "version": block.header.version.to_consensus(),
                    "merkleroot": block.header.merkle_root, "nTx": block.txdata.len(),
                    "time": block.header.time, "nonce": block.header.nonce,
                    "bits": "207fffff", "chainwork": "00", "difficulty": 1.0,
                })
            }
            "getrawtransaction" if request["params"][1] == true => {
                let Some(tx) = self.transactions.get(request["params"][0].as_str().unwrap()) else {
                    return Value::Null;
                };
                let hash = self
                    .canonical
                    .values()
                    .find(|hash| self.block_by_hash(**hash).txdata.contains(tx));
                json!({
                    "txid": tx.compute_txid(), "hash": tx.compute_wtxid(), "hex": serialize_hex(tx),
                    "size": tx.total_size(), "vsize": tx.vsize(), "version": tx.version.0,
                    "locktime": tx.lock_time.to_consensus_u32(), "vin": [], "vout": [],
                    "blockhash": hash,
                })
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
        if txdata.iter().any(|tx| tx.input.iter().any(|input| !input.witness.is_empty())) {
            // Commit the proposal witness so changing only the wallet bytes invalidates the block.
            // Adapted from Via's reader fixture (commit all supplied transactions with witnesses).
            // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_btc_storage/tests/reader.rs#L1388-L1399
            block.txdata.extend(txdata);
            block.txdata[0].input[0].witness = Witness::from_slice(&[[0u8; 32]]);
            let commitment =
                Block::compute_witness_commitment(&block.witness_root().unwrap(), &[0; 32]);
            block.txdata[0].output.push(TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::from_bytes(
                    [vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed], commitment.to_byte_array().to_vec()]
                        .concat(),
                ),
            });
        } else {
            block.txdata = txdata;
        }
        block.header.merkle_root =
            block.compute_merkle_root().unwrap_or_else(bitcoin::TxMerkleNode::all_zeros);
        let hash = block.block_hash();
        self.canonical.insert(height, hash);
        self.blocks.insert(hash, (height, block));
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

    /// Returns the proposal and its approval so tests can mine them independently.
    pub fn bridge_update(
        &mut self,
        governance: &Address,
        bridge: &Address,
        verifiers: &[Address],
    ) -> (Transaction, Transaction) {
        let mut fields: Vec<_> =
            verifiers.iter().map(|verifier| verifier.to_string().into_bytes()).collect();
        fields.push(bridge.to_string().into_bytes());
        let mut proposal =
            inscription(via_btc_client::types::UPGRADE_BRIDGE_MSG.as_bytes(), fields);
        // Txid skips witness holding inscription: each proposal needs distinct lock time.
        proposal.lock_time = absolute::LockTime::from_consensus(self.transactions.len() as u32);
        let approval = self.approve_bridge(governance, &proposal);
        (proposal, approval)
    }

    pub(crate) fn approve_bridge(
        &mut self,
        governance: &Address,
        proposal: &Transaction,
    ) -> Transaction {
        let mut payload = b"VIA_PROTOCOL:BRI\0".to_vec();
        payload.extend(proposal.compute_txid().to_byte_array());
        self.transactions.insert(proposal.compute_txid().to_string(), proposal.clone());
        self.approval(governance, &payload)
    }

    /// Bootstrap inscription for `wallets`, starting at block 1.
    pub fn bootstrap(&mut self, wallets: &SystemWallets) -> ViaGenesisConfig {
        let mut fields = vec![
            1_u32.to_be_bytes().to_vec(),
            packed_version(ProtocolVersionId::Version27),
            vec![1; 32],
            vec![2; 32],
            vec![3; 32],
            vec![4; 32],
            wallets.governance.to_string().into_bytes(),
            wallets.sequencer.to_string().into_bytes(),
            wallets.bridge.to_string().into_bytes(),
        ];
        fields.extend(wallets.verifiers.iter().map(|address| address.to_string().into_bytes()));
        let tx = inscription(b"SystemBootstrappingMessage", fields);
        let txid = tx.compute_txid();
        self.transactions.insert(txid.to_string(), tx);
        ViaGenesisConfig { bootstrap_txids: vec![txid.to_string()] }
    }
}
