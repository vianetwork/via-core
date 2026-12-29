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
#[cfg(test)]
use via_btc_client::indexer::UpgradeScanMode;
use via_btc_client::{client::BitcoinClient, types::NodeAuth};
use zksync_config::configs::{via_btc_client::ViaBtcClientConfig, via_consensus::ViaGenesisConfig};
use zksync_types::{
    btc_block::ScanCheckpoint, protocol_version::ProtocolSemanticVersion,
    via_wallet::SystemWallets, ProtocolVersionId, H256,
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

pub fn batch_proof(
    chain: &mut Chain,
    number: u32,
    hash: H256,
    parent: H256,
    nonce: u32,
) -> Transaction {
    use via_btc_client::types::{L1_BATCH_DA_REFERENCE_MSG, PROOF_DA_REFERENCE_MSG};

    let mut batch = inscription(
        L1_BATCH_DA_REFERENCE_MSG.as_bytes(),
        vec![
            hash.as_bytes().to_vec(),
            number.to_be_bytes().to_vec(),
            b"fixture".to_vec(),
            format!("batch-{number}-{hash}").into_bytes(),
            parent.as_bytes().to_vec(),
        ],
    );
    // The txid excludes the inscription, and a later batch may reuse a proof's lock time.
    batch.input[0].sequence = bitcoin::Sequence::ZERO;
    batch.lock_time = absolute::LockTime::from_consensus(chain.transactions.len() as u32 + 1);
    let txid = batch.compute_txid();
    chain.transactions.insert(txid.to_string(), batch);
    let mut proof = inscription(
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

pub fn vote_for(proof: bitcoin::Txid) -> Transaction {
    inscription(
        via_btc_client::types::VALIDATOR_ATTESTATION_MSG.as_bytes(),
        vec![proof.to_byte_array().to_vec(), b"OP_1".to_vec()],
    )
}

#[test]
fn consecutive_batches_do_not_shadow_earlier_proofs() {
    let mut chain = Chain::default();
    let first = batch_proof(&mut chain, 1, H256::repeat_byte(1), H256::zero(), 2);
    let second = batch_proof(&mut chain, 2, H256::repeat_byte(2), H256::repeat_byte(1), 3);
    for proof in [first, second] {
        assert!(chain.transactions.insert(proof.compute_txid().to_string(), proof).is_none());
    }
    assert_eq!(chain.transactions.len(), 4);
}

fn packed_version(version: ProtocolSemanticVersion) -> Vec<u8> {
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
    pub fn checkpoint(&self, height: u32) -> ScanCheckpoint {
        ScanCheckpoint::at(height, self.canonical[&height])
    }

    pub fn block_by_hash(&self, hash: BlockHash) -> &Block {
        &self.blocks[&hash].1
    }

    /// Answers the Bitcoin RPC calls a scanner makes.
    pub fn answer(&self, request: &Value) -> Value {
        match request["method"].as_str().unwrap() {
            "getblockcount" => json!(self.canonical.keys().max().unwrap()),
            "getblockhash" => {
                json!(self.canonical.get(&(request["params"][0].as_u64().unwrap() as u32)))
            }
            method @ ("getblock" | "getblockheader") => {
                let hash: BlockHash = request["params"][0].as_str().unwrap().parse().unwrap();
                let Some((height, block)) = self.blocks.get(&hash) else {
                    return Value::Null;
                };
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
                    "nextblockhash": if confirmations > 0 { self.canonical.get(&(height + 1)) } else { None },
                    "version": block.header.version.to_consensus(),
                    "merkleroot": block.header.merkle_root, "nTx": block.txdata.len(),
                    "time": block.header.time, "nonce": block.header.nonce,
                    "bits": "207fffff", "chainwork": "00", "difficulty": 1.0,
                })
            }
            "getrawtransaction" => {
                let Some(tx) = self.transactions.get(request["params"][0].as_str().unwrap()) else {
                    return Value::Null;
                };
                if request["params"][1] != true {
                    return json!(serialize_hex(tx));
                }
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
            method => panic!("unexpected Bitcoin RPC {method}"),
        }
    }

    pub fn block(&mut self, height: u32, fork: u32, txdata: Vec<Transaction>) -> BlockHash {
        let mut block = bitcoin::blockdata::constants::genesis_block(Network::Regtest);
        block.header.nonce = height + fork;
        block.header.time = 1_599_974_800 + 600 * height;
        block.header.prev_blockhash = self
            .canonical
            .get(&height.saturating_sub(1))
            .copied()
            .unwrap_or_else(BlockHash::all_zeros);
        if txdata.iter().any(|tx| tx.input.iter().any(|input| !input.witness.is_empty())) {
            // Changing only wallet bytes in the proposal witness must invalidate the block.
            // Adapted from Via's reader fixture (include proposal and approval in either order).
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
        } else if !txdata.is_empty() {
            block.txdata = txdata;
        }
        block.header.merkle_root =
            block.compute_merkle_root().unwrap_or_else(bitcoin::TxMerkleNode::all_zeros);
        let hash = block.block_hash();
        self.canonical.insert(height, hash);
        self.blocks.insert(hash, (height, block));
        hash
    }

    /// Spends a historical output of `governance`.
    /// Via's tools push the tag and its value separately.
    pub fn approval(&mut self, governance: &Address, tag: &[u8], value: &[u8]) -> Transaction {
        let mut funding = transaction(vec![TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: governance.script_pubkey(),
        }]);
        funding.lock_time = absolute::LockTime::from_consensus(self.transactions.len() as u32);
        let mut approval = transaction(vec![
            TxOut { value: Amount::from_sat(90_000), script_pubkey: governance.script_pubkey() },
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::builder()
                    .push_opcode(bitcoin::opcodes::all::OP_RETURN)
                    .push_slice(push(tag))
                    .push_slice(push(value))
                    .into_script(),
            },
        ]);
        approval.input[0].previous_output = OutPoint { txid: funding.compute_txid(), vout: 0 };
        self.transactions.insert(funding.compute_txid().to_string(), funding);
        approval
    }

    // Both readers use this synthetic proposal with an explicit version for replay and patch tests.
    // https://github.com/vianetwork/via-core/blob/d7612c678a8a06c7cb5357a4839d627e3a7e3999/core/node/via_btc_watch/src/test/checkpoint.rs#L95-L105
    pub fn protocol_upgrade(
        &mut self,
        governance: &Address,
        version: ProtocolSemanticVersion,
    ) -> (Transaction, Transaction) {
        let mut proposal = inscription(
            b"SystemContractUpgradeProposal",
            vec![packed_version(version), vec![2; 32], vec![3; 32], vec![4; 32]],
        );
        proposal.lock_time = absolute::LockTime::from_consensus(self.transactions.len() as u32 + 1);
        let approval = self.approve_upgrade(governance, &proposal);
        (proposal, approval)
    }

    pub fn approve_upgrade(&mut self, governance: &Address, proposal: &Transaction) -> Transaction {
        let id = proposal.compute_txid();
        self.transactions.insert(id.to_string(), proposal.clone());
        self.approval(governance, b"VIA_PROTOCOL:UPGRADE", &id.to_byte_array())
    }

    /// `governance` hands governance to `new`.
    pub fn governance_update(&mut self, governance: &Address, new: &Address) -> Transaction {
        self.approval(governance, b"VIA_PROTOCOL:GOV", new.to_string().as_bytes())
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

    pub fn approve_bridge(&mut self, governance: &Address, proposal: &Transaction) -> Transaction {
        let id = proposal.compute_txid();
        self.transactions.insert(id.to_string(), proposal.clone());
        self.approval(governance, b"VIA_PROTOCOL:BRI", &id.to_byte_array())
    }

    /// Approve the same proposal on either side of a return to the original bridge.
    pub fn reapprove_bridge(&mut self, old: &SystemWallets, next: &SystemWallets) -> bitcoin::Txid {
        let (first, away) = self.bridge_update(&old.governance, &next.bridge, &next.verifiers);
        let (second, back) = self.bridge_update(&old.governance, &old.bridge, &old.verifiers);
        let again = self.approve_bridge(&old.governance, &first);
        let id = again.compute_ntxid().into();
        self.block(2, 0, vec![first, away]);
        self.block(3, 0, vec![second, back]);
        self.block(4, 0, vec![again]);
        id
    }

    /// Approvals at 2 and 3 first find their respective proposals in 9 and 12.
    pub fn late_approvals(old: &SystemWallets) -> (Self, ViaGenesisConfig) {
        let mut chain = Self::default();
        let genesis = chain.bootstrap(old);
        let (a, first) = chain.bridge_update(&old.governance, &old.bridge, &old.verifiers);
        let (b, second) = chain.bridge_update(&old.governance, &old.bridge, &old.verifiers);
        chain.block(2, 0, vec![first]);
        chain.block(3, 0, vec![second]);
        for height in 4..=12 {
            let body = match height {
                9 => vec![a.clone()],
                12 => vec![b.clone()],
                _ => Vec::new(),
            };
            chain.block(height, 0, body);
        }
        (chain, genesis)
    }

    /// Bootstrap inscription for `wallets`, starting at block 1.
    pub fn bootstrap(&mut self, wallets: &SystemWallets) -> ViaGenesisConfig {
        self.bootstrap_at(1, wallets)
    }

    pub fn bootstrap_at(&mut self, height: u32, wallets: &SystemWallets) -> ViaGenesisConfig {
        let mut fields = vec![
            height.to_be_bytes().to_vec(),
            packed_version(ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into())),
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
        self.block(height, 0, vec![tx.clone()]);
        self.transactions.insert(txid.to_string(), tx);
        ViaGenesisConfig { bootstrap_txids: vec![txid.to_string()] }
    }
}

#[tokio::test]
async fn one_opening_governance_wallet_can_rotate_all_roles_in_either_order() -> anyhow::Result<()>
{
    use via_btc_client::{
        client::CheckpointStatus,
        indexer::BitcoinInscriptionIndexer,
        inscriber::test_utils::{get_mock_inscriber_and_conditions, MockBitcoinOpsConfig},
        types::{InscriptionMessage, UpdateBridgeProposalInput},
    };
    use zksync_types::via_wallet::WalletRole;

    use crate::{bitcoin_rpc::BitcoinRpcServer, utils::test_wallets};

    let opening = test_wallets();
    let governance = p2wpkh(6);
    let sequencer = p2wpkh(5);
    let bridge = fixture_wallets().bridge;
    for (count, competing) in [(2, false), (4, false), (4, true)] {
        let verifiers: Vec<_> = (1..=count).map(p2wpkh).collect();
        let mut chain = Chain::default();
        chain.block(1, 0, vec![]);
        let saved = chain.checkpoint(1);
        let proposal = get_mock_inscriber_and_conditions(MockBitcoinOpsConfig {
            network: Some(Network::Regtest),
            ..MockBitcoinOpsConfig::default()
        })
        .prepare_inscribe(
            &InscriptionMessage::UpdateBridgeProposal(UpdateBridgeProposalInput {
                bridge_musig2_address: bridge.as_unchecked().clone(),
                verifier_p2wpkh_addresses: verifiers
                    .iter()
                    .map(|address| address.as_unchecked().clone())
                    .collect(),
            }),
            None,
        )
        .await?
        .final_reveal_tx
        .tx;
        let approval = chain.approve_bridge(&opening.governance, &proposal);
        let id = bitcoin::Txid::from(approval.compute_ntxid());
        let mut updates = vec![
            chain.governance_update(&opening.governance, &governance),
            chain.approval(
                &opening.governance,
                b"VIA_PROTOCOL:SEQ",
                sequencer.to_string().as_bytes(),
            ),
            approval,
            proposal,
        ];
        // The second approval names the same addresses. It competes only if its proposal is timely.
        let (second, approve_second) =
            chain.bridge_update(&opening.governance, &bridge, &verifiers);
        updates.push(approve_second);
        let mut later = Vec::new();
        if competing {
            updates.push(second);
        } else {
            later.push(second);
        }
        if count == 4 {
            updates.reverse();
        } else {
            // Neither a proposal for another network nor a deposit competes with the valid approval.
            let other =
                Address::p2wpkh(&CompressedPublicKey(keypair(7).public_key()), Network::Bitcoin);
            let (wrong_network, approve_wrong) =
                chain.bridge_update(&opening.governance, &other, &verifiers);
            let payment = deposit(&opening.bridge);
            let approve_payment = chain.approve_bridge(&opening.governance, &payment);
            updates.extend([wrong_network, approve_wrong, payment, approve_payment]);
        }
        chain.block(2, 0, updates);
        chain.block(3, 0, later);
        let approval_block = chain.checkpoint(2).block;
        let later_block = chain.checkpoint(3).block;
        let bodies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = bodies.clone();
        let server = BitcoinRpcServer::new(None, false, move |_, request| {
            if request["method"] == "getblock" {
                reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            chain.answer(&request)
        })?;
        let client = regtest_client(&server.url("watcher"));
        let CheckpointStatus::Active(start) = client.check_checkpoint(saved).await? else {
            anyhow::bail!("Opening block must be active");
        };
        let mut reader = BitcoinInscriptionIndexer::new(client, Arc::new(opening.clone()));
        let scan = reader.scan(start, 3, UpgradeScanMode::Required).await?;
        // The approval body proves every proposal mined in it, regardless of transaction order.
        assert_eq!(
            bodies.load(std::sync::atomic::Ordering::Relaxed),
            if competing { 1 } else { 2 }
        );
        assert_eq!(scan.checkpoint.block, approval_block);
        let changes = scan.wallets.0;
        assert_eq!(*reader.get_state(), opening);
        assert_eq!(changes[&WalletRole::Gov].addresses, [governance.clone()]);
        assert_eq!(changes[&WalletRole::Sequencer].addresses, [sequencer.clone()]);
        if competing {
            assert_eq!(scan.checkpoint.required, None);
            assert_eq!(changes.len(), 2);
            continue;
        }
        assert_eq!(scan.checkpoint.required, Some(later_block));
        assert_eq!(changes[&WalletRole::Bridge].addresses, [bridge.clone()]);
        assert_eq!(changes[&WalletRole::Verifier].addresses, verifiers);
        assert_eq!(changes[&WalletRole::Bridge].txid, id);
        assert_eq!(changes[&WalletRole::Verifier].txid, id);
    }
    Ok(())
}

#[tokio::test]
async fn catch_up_checks_local_headers_and_abandons_a_stale_branch() -> anyhow::Result<()> {
    use std::sync::Mutex;

    use via_btc_client::{
        client::CheckpointStatus, indexer::BitcoinInscriptionIndexer, types::FullInscriptionMessage,
    };

    for stale in [false, true] {
        let wallets = fixture_wallets();
        let payment = deposit(&wallets.bridge);
        let id = payment.compute_txid();
        let mut chain = Chain::default();
        chain.block(1, 0, vec![]);
        let saved = chain.checkpoint(1);
        if stale {
            for height in 2..=51 {
                chain.block(height, 9, vec![]);
            }
        }
        let old = chain.canonical.clone();
        for height in 2..=50 {
            chain.block(height, 0, vec![]);
        }
        chain.block(51, 0, vec![payment]);
        let expected = chain.checkpoint(51);
        let source = if stale { &old } else { &chain.canonical };
        let rows: Vec<_> = (2..=51).map(|h| (i64::from(h), source[&h].to_string())).collect();
        let counts = Arc::new(Mutex::new((0, 0, 0)));
        let hits = counts.clone();
        let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
            let reply = chain.answer(&request);
            let mut hits = hits.lock().unwrap();
            hits.0 += 1;
            hits.1 += usize::from(request["method"] == "getblock");
            hits.2 += usize::from(reply["confirmations"] == -1);
            reply
        })?;
        let client = regtest_client(&server.url("reader"));
        let CheckpointStatus::Active(start) = client.check_checkpoint(saved).await? else {
            anyhow::bail!("The saved block is common to both branches");
        };
        let mut reader = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(wallets));
        let scan =
            reader.scan(start.with_headers(&rows, 51), 51, UpgradeScanMode::Required).await?;
        client.confirm_progress(Some(saved), scan.checkpoint, 0).await?;
        assert_eq!(scan.checkpoint, expected);
        assert!(
            matches!(scan.messages.as_slice(), [FullInscriptionMessage::L1ToL2Message(m)] if m.common.tx_id == id)
        );
        let (calls, bodies, inactive) = *counts.lock().unwrap();
        assert_eq!(bodies, 50);
        assert_eq!(inactive, usize::from(stale));
        assert!(calls <= if stale { 87 } else { 69 }, "{calls} Bitcoin calls");
    }
    Ok(())
}

#[tokio::test]
async fn history_extends_the_saved_path_once_and_rechecks_both_endpoints() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use via_btc_client::{client::CheckpointStatus, indexer::BitcoinInscriptionIndexer};

    let old = fixture_wallets();
    let (chain, _) = Chain::late_approvals(&old);
    let mut saved = chain.checkpoint(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let headers = calls.clone();
    let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
        if request["method"] == "getblockheader" {
            headers.fetch_add(1, Ordering::SeqCst);
        }
        chain.answer(&request)
    })?;
    let client = regtest_client(&server.url("history"));
    let mut reader = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(old));
    for (height, expected) in
        [(2, (2..=9).collect::<Vec<_>>()), (3, vec![3, 10, 11, 12]), (4, vec![4])]
    {
        calls.store(0, Ordering::SeqCst);
        let CheckpointStatus::Active(start) = client.check_history_checkpoint(saved).await? else {
            anyhow::bail!("The saved path is still active");
        };
        if saved.required.is_some() {
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
        let scan = reader.scan(start, height, UpgradeScanMode::Ignore).await?;
        assert_eq!(scan.verified.iter().map(|b| b.height).collect::<Vec<_>>(), expected);
        client.confirm_checkpoint(scan.checkpoint).await?;
        saved = scan.checkpoint;
    }
    let CheckpointStatus::Active(start) = client.check_checkpoint(saved).await? else {
        anyhow::bail!("The saved path is still active");
    };
    let scan = reader.scan(start.with_headers(&[], 10), 5, UpgradeScanMode::Required).await?;
    assert_eq!(
        scan.verified.iter().map(|b| b.height).collect::<Vec<_>>(),
        (5..=10).collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test]
async fn repeated_admission_reuses_links_but_checks_both_saved_blocks() -> anyhow::Result<()> {
    use std::sync::Mutex;

    use via_btc_client::{client::CheckpointStatus, traits::BitcoinOps};
    use zksync_types::btc_block::ReplacedBlock;

    let mut chain = Chain::default();
    for h in 1..=6 {
        chain.block(h, 0, vec![]);
    }
    let mut saved = chain.checkpoint(1);
    let late = chain.checkpoint(6).block;
    saved.required = Some(late);
    let state = Arc::new(Mutex::new((chain, Vec::new(), false)));
    let source = state.clone();
    let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
        let mut state = source.lock().unwrap();
        let reply = state.0.answer(&request);
        state.1.push(reply["height"].as_u64().unwrap_or_default());
        if reply["height"] == 6 && std::mem::take(&mut state.2) {
            state.0.block(6, 11, vec![]);
        }
        reply
    })?;
    let client = regtest_client(&server.url("admission"));
    let canonical = state.lock().unwrap().0.canonical.clone();
    // Prime the upper links only. The lower endpoint can be on another branch.
    let mut upper = saved;
    upper.block = state.lock().unwrap().0.checkpoint(4).block;
    let middle = state.lock().unwrap().0.checkpoint(5).block;
    upper.required = Some(middle);
    assert_eq!(client.verified_tip(upper).await?, 6);
    state.lock().unwrap().1.clear();
    upper.required = Some(late);
    assert_eq!(client.verified_tip(upper).await?, 6);
    assert_eq!(state.lock().unwrap().1, [4, 6]);
    let mut other = saved;
    other.block.hash = state.lock().unwrap().0.block(1, 11, vec![]);
    let error = client.verified_tip(other).await.unwrap_err();
    assert_eq!(error.downcast::<ReplacedBlock>()?.0, other.block);
    state.lock().unwrap().0.canonical = canonical.clone();

    // Replace only the endpoint after it answers, while all missing lower links remain active.
    state.lock().unwrap().2 = true;
    let result = client.check_history_checkpoint(saved).await?;
    assert!(matches!(result, CheckpointStatus::Replaced(block) if block == late));
    state.lock().unwrap().0.canonical = canonical.clone();
    state.lock().unwrap().1.clear();
    assert_eq!(client.verified_tip(saved).await?, 6);
    assert_eq!(state.lock().unwrap().1, [1, 6, 4, 3, 2, 6]);
    saved.block = state.lock().unwrap().0.checkpoint(2).block;
    state.lock().unwrap().1.clear();
    assert_eq!(client.verified_tip(saved).await?, 6);
    assert_eq!(state.lock().unwrap().1, [2, 6]);

    // A replay without a dependency can follow a different successor and then retry the old path.
    let (proof, payments) = {
        let mut state = state.lock().unwrap();
        state.1.clear();
        for height in 3..=6 {
            state.0.block(height, 12, vec![]);
        }
        (state.0.checkpoint(2), state.0.checkpoint(6))
    };
    assert_eq!(client.verified_tip(proof).await?, 6);
    assert_eq!(client.verified_tip(payments).await?, 6);
    state.lock().unwrap().0.canonical = canonical.clone();
    assert_eq!(client.verified_tip(saved).await?, 6);
    assert_eq!(state.lock().unwrap().1, [2, 6, 2, 6]);

    // A retry can still use the parents of block 5 after its successor changes.
    let mut earlier = saved;
    earlier.required = Some(middle);
    let successor = state.lock().unwrap().0.block(6, 11, vec![]);
    state.lock().unwrap().1.clear();
    let CheckpointStatus::Active(start) = client.check_history_checkpoint(earlier).await? else {
        anyhow::bail!("The saved endpoint did not change");
    };
    assert_eq!(state.lock().unwrap().1, [2, 5]);
    assert_eq!(start.opening_path()?.last(), earlier.required.as_ref());
    start.check_saved_headers(vec![(6, successor.to_string())])?;

    // The opening reply names a different successor before the new endpoint rejoins cached parents.
    let mut joined = saved;
    {
        let mut state = state.lock().unwrap();
        joined.required = Some(state.0.checkpoint(6).block);
        state.0.block(3, 11, vec![]);
        state.1.clear();
    }
    let error = client.verified_tip(joined).await.unwrap_err();
    assert_eq!(error.downcast::<ReplacedBlock>()?.0, joined.through());
    assert_eq!(state.lock().unwrap().1, [2, 6]);
    state.lock().unwrap().0.canonical = canonical.clone();

    state.lock().unwrap().0.canonical.remove(&6);
    let error = client.verified_tip(saved).await.unwrap_err();
    assert!(!error.is::<ReplacedBlock>(), "{error:#}");
    state.lock().unwrap().0.canonical = canonical.clone();
    assert_eq!(client.verified_tip(saved).await?, 6);
    for fork in [2, 3, 5, 6] {
        let current = {
            let mut state = state.lock().unwrap();
            for h in fork..=6 {
                state.0.block(h, 11, vec![]);
            }
            let mut current = state.0.checkpoint(2);
            current.required = Some(state.0.checkpoint(6).block);
            current
        };
        let error = client.verified_tip(saved).await.unwrap_err();
        let lost = error.downcast::<ReplacedBlock>()?.0;
        assert_eq!(lost, if fork == 2 { saved.block } else { late });
        assert_eq!(client.verified_tip(current).await?, 6);
        state.lock().unwrap().0.canonical = canonical.clone();
    }
    Ok(())
}

#[tokio::test]
async fn inconsistent_successors_cannot_authorize_or_displace_saved_work() -> anyhow::Result<()> {
    use via_btc_client::{client::DetectorWindow, traits::BitcoinOps};
    use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
    use zksync_types::btc_block::ReplacedBlock;

    for impossible in [false, true] {
        let mut chain = Chain::default();
        for height in 1..=3 {
            chain.block(height, 0, vec![]);
        }
        let mut saved = chain.checkpoint(1);
        saved.required = Some(chain.checkpoint(3).block);
        let rows = [(2, chain.canonical[&2].to_string())];
        let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
            let mut reply = chain.answer(&request);
            if request["method"] == "getblockheader" && reply["height"] == 2 {
                if impossible {
                    reply["confirmations"] = json!(1);
                    reply["nextblockhash"] = json!(BlockHash::all_zeros());
                } else {
                    reply["nextblockhash"] = Value::Null;
                }
            }
            reply
        })?;
        let client = regtest_client(&server.url("watch"));
        let err = client.verified_tip(saved).await.unwrap_err();
        assert!(!err.is::<ReplacedBlock>(), "{err:#}");
        let err = DetectorWindow::default()
            .check(&client, &ViaReorgDetectorConfig::for_tests(), 2..=2, &rows, Some(saved))
            .await
            .err()
            .expect("A malformed header cannot prove the path");
        assert!(!err.is::<ReplacedBlock>(), "{err:#}");
    }
    Ok(())
}

#[cfg(test)]
async fn active_reader(
    source: &Arc<std::sync::Mutex<Chain>>,
    saved: ScanCheckpoint,
) -> anyhow::Result<(
    crate::bitcoin_rpc::BitcoinRpcServer,
    via_btc_client::indexer::BitcoinInscriptionIndexer,
    via_btc_client::client::ActiveCheckpoint,
)> {
    let source = source.clone();
    let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
        source.lock().unwrap().answer(&request)
    })?;
    let client = regtest_client(&server.url("watch"));
    let via_btc_client::client::CheckpointStatus::Active(start) =
        client.check_checkpoint(saved).await?
    else {
        anyhow::bail!("Expected an active fixture checkpoint");
    };
    let reader = via_btc_client::indexer::BitcoinInscriptionIndexer::new(
        client,
        Arc::new(fixture_wallets()),
    );
    Ok((server, reader, start))
}

#[tokio::test]
async fn a_stripped_block_cannot_hide_a_witness_inscription() -> anyhow::Result<()> {
    let mut chain = Chain::default();
    chain.block(1, 0, vec![]);
    let saved = chain.checkpoint(1);
    let hash = chain.block(2, 0, vec![vote_for(bitcoin::Txid::all_zeros())]);
    let body = &mut chain.blocks.get_mut(&hash).unwrap().1;
    for input in body.txdata.iter_mut().flat_map(|tx| &mut tx.input) {
        input.witness.clear();
    }
    assert_eq!(body.block_hash(), hash);
    assert!(body.check_merkle_root());
    let rpc = Arc::new(std::sync::Mutex::new(chain));
    let (_server, mut reader, start) = active_reader(&rpc, saved).await?;
    let err = reader
        .scan(start, 2, UpgradeScanMode::Required)
        .await
        .expect_err("The witness commitment requires a witness");
    assert!(err.to_string().contains("Invalid Bitcoin block body"), "{err:#}");
    Ok(())
}

#[tokio::test]
async fn a_bad_body_cannot_hide_a_changed_parent_at_the_saved_boundary() -> anyhow::Result<()> {
    use zksync_types::btc_block::ReplacedBlock;

    let mut chain = Chain::default();
    for height in 1..=3 {
        chain.block(height, 0, vec![]);
    }
    let mut saved = chain.checkpoint(1);
    let required = chain.checkpoint(2).block;
    saved.required = Some(required);
    let source = Arc::new(std::sync::Mutex::new(chain));
    let (_server, mut reader, start) = active_reader(&source, saved).await?;
    {
        let mut chain = source.lock().unwrap();
        chain.block(2, 10, vec![]);
        let hash = chain.block(3, 10, vec![]);
        chain.blocks.get_mut(&hash).unwrap().1.txdata.clear();
    }
    let err = reader
        .scan(start, 3, UpgradeScanMode::Required)
        .await
        .expect_err("The saved dependency was replaced");
    assert_eq!(err.downcast::<ReplacedBlock>()?.0, required);
    Ok(())
}

#[tokio::test]
async fn an_inactive_saved_header_still_identifies_its_parent() -> anyhow::Result<()> {
    use via_btc_client::client::CheckpointStatus;

    for (fork, switch_back, invalid_parent) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (true, false, true),
        (false, false, true),
    ] {
        let mut chain = Chain::default();
        for height in 1..=4 {
            chain.block(height, 0, vec![]);
        }
        let mut saved = chain.checkpoint(2);
        let required = chain.checkpoint(4).block;
        saved.required = Some(required);
        let original = chain.canonical.clone();
        if fork {
            chain.block(3, 10, vec![]);
            chain.block(4, 10, vec![]);
        }
        let source = std::sync::Mutex::new(chain);
        let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
            let mut chain = source.lock().unwrap();
            let mut reply = chain.answer(&request);
            if request["method"] == "getblockheader" {
                if reply["height"] == 2 && !(invalid_parent && fork) {
                    chain.canonical.remove(&4);
                } else if reply["height"] == 4 && invalid_parent {
                    reply["previousblockhash"] = json!(BlockHash::all_zeros());
                } else if reply["height"] == 4 && switch_back {
                    chain.canonical.clone_from(&original);
                }
            }
            reply
        })?;
        let client = regtest_client(&server.url("watch"));
        let result = client.check_checkpoint(saved).await;
        if fork {
            assert!(
                matches!(result, Ok(CheckpointStatus::Replaced(block)) if block == required),
                "{result:?}"
            );
        } else {
            // The node fell behind without ever contradicting the saved path.
            assert!(result.is_err(), "{result:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_detector_comparison_uses_only_links_to_the_saved_block() -> anyhow::Result<()>
{
    use std::sync::Mutex;

    use via_btc_client::client::{DetectorWindow, HeaderUpdate};
    use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
    use zksync_types::btc_block::ReplacedBlock;

    let mut chain = Chain::default();
    for height in 1..=4 {
        chain.block(height, 0, vec![]);
    }
    let saved = chain.checkpoint(4);
    let rows = (1..=4).map(|h| (i64::from(h), chain.canonical[&h].to_string())).collect::<Vec<_>>();
    let source = Arc::new(Mutex::new(chain));
    let live = source.clone();
    let server = crate::bitcoin_rpc::BitcoinRpcServer::new(None, false, move |_, request| {
        live.lock().unwrap().answer(&request)
    })?;
    let client = regtest_client(&server.url("detector"));
    let config = ViaReorgDetectorConfig::for_tests();
    let mut window = DetectorWindow::default();
    let initial = window.check(&client, &config, 1..=4, &rows, Some(saved)).await?;
    assert!(matches!(initial, HeaderUpdate::Append(blocks) if blocks.is_empty()));
    let other = {
        let mut chain = source.lock().unwrap();
        chain.block(3, 10, vec![]);
        chain.block(4, 10, vec![]);
        let other = chain.checkpoint(4);
        chain.canonical.remove(&4);
        other
    };
    let cold = DetectorWindow::default()
        .check(&client, &config, 1..=4, &rows, Some(saved))
        .await
        .err()
        .expect("The inactive saved header and active successor disagree at height 3");
    assert_eq!(cold.downcast::<ReplacedBlock>()?.0, saved.block);
    for checkpoint in [other, saved] {
        let error = window
            .check(&client, &config, 3..=4, &[], Some(checkpoint))
            .await
            .err()
            .expect("the tip is unavailable");
        let lost = error.downcast_ref::<ReplacedBlock>().map(|r| r.0);
        assert_eq!(lost, (checkpoint == saved).then_some(saved.block), "{error:#}");
    }
    Ok(())
}

#[tokio::test]
async fn a_malformed_detector_row_cannot_establish_or_hide_a_replacement() -> anyhow::Result<()> {
    use std::sync::Mutex;

    use via_btc_client::client::DetectorWindow;
    use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;
    use zksync_types::btc_block::ReplacedBlock;

    use crate::bitcoin_rpc::BitcoinRpcServer;

    let mut chain = Chain::default();
    chain.block(1, 0, vec![]);
    let saved = chain.checkpoint(1);
    let state = Arc::new(Mutex::new(chain));
    let source = state.clone();
    let server =
        BitcoinRpcServer::new(None, false, move |_, req| source.lock().unwrap().answer(&req))?;
    let client = regtest_client(&server.url("detector"));
    let mut window = DetectorWindow::default();
    let config = ViaReorgDetectorConfig::for_tests();
    let rows = [(1, "invalid".to_owned())];
    for changed in [false, true] {
        if changed {
            state.lock().unwrap().block(1, 7, vec![]);
        }
        let Err(error) = window.check(&client, &config, 1..=1, &rows, Some(saved)).await else {
            anyhow::bail!("Malformed detector data authorized a header update");
        };
        assert_eq!(error.is::<ReplacedBlock>(), changed, "{error:#}");
    }
    Ok(())
}

#[tokio::test]
async fn detector_cannot_join_new_headers_from_different_branches() -> anyhow::Result<()> {
    use std::sync::Mutex;

    use via_btc_client::client::{DetectorWindow, HeaderUpdate};
    use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;

    use crate::bitcoin_rpc::BitcoinRpcServer;

    let mut chain = Chain::default();
    for height in 1..=5 {
        chain.block(height, 0, vec![]);
    }
    let saved = chain.checkpoint(3);
    let rows = [(3, saved.block.hash.to_string())];
    let stale = chain.canonical[&4];
    let source = Arc::new(Mutex::new(chain));
    let live = source.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, request| {
        let mut chain = live.lock().unwrap();
        let reply = chain.answer(&request);
        if request["method"] == "getblockheader"
            && reply["height"] == 3
            && chain.canonical[&4] == stale
        {
            for height in 4..=6 {
                chain.block(height, 1, vec![]);
            }
        }
        reply
    })?;
    let client = regtest_client(&server.url("detector"));
    let config = ViaReorgDetectorConfig::for_tests();
    let mut window = DetectorWindow::default();
    // The old reply names 4A. A later active block 5B cannot be appended to it.
    assert!(matches!(window.check(&client, &config, 1..=3, &rows, Some(saved)).await, Err(err)
        if !err.is::<zksync_types::btc_block::ReplacedBlock>()));
    let HeaderUpdate::Append(blocks) =
        window.check(&client, &config, 1..=3, &rows, Some(saved)).await?
    else {
        anyhow::bail!("A fork above the saved block displaced it");
    };
    let chain = source.lock().unwrap();
    assert_eq!(blocks, (4..=6).map(|h| (i64::from(h), chain.canonical[&h])).collect::<Vec<_>>());
    Ok(())
}
