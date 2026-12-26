use std::{borrow::Cow, collections::HashMap, sync::Arc};

use anyhow::Context as _;
use bitcoin::{Amount, Block, BlockHash, OutPoint, Transaction as BitcoinTransaction, Txid};
use tracing::{debug, instrument};

mod parser;
pub use parser::{get_eth_address, MessageParser};
use zksync_basic_types::L1BatchNumber;
use zksync_types::via_wallet::SystemWallets;

use crate::{
    client::BitcoinClient,
    traits::BitcoinOps,
    types::{BitcoinClientResult, BitcoinError, BitcoinIndexerResult, FullInscriptionMessage},
};

mod scan;
mod wallets;
pub use scan::{ScannedBlocks, UpgradeScanMode};
pub mod withdrawal;

/// Controls withdrawal provenance work independently of deposit and system-message ingestion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WithdrawalScanMode {
    /// Fail the whole scan on unavailable parents or credible malformed metadata.
    /// Worst case: one RPC per distinct historical candidate parent per block scan,
    /// including third-party candidates. Same-block parents and repeats are cached.
    #[default]
    Required,
    /// Do not recognize withdrawals or fetch their parents; still parse deposits.
    Ignore,
}

type WithdrawalParents<'a> = HashMap<Txid, Option<Cow<'a, [bitcoin::TxOut]>>>;

/// The main indexer struct for processing Bitcoin inscriptions.
///
/// Every role's authoritative Bitcoin node needs `txindex=1` to fetch historical parents.
/// A failed funding lookup aborts the block range before the reader advances its checkpoint.
#[derive(Debug, Clone)]
pub struct BitcoinInscriptionIndexer<C = BitcoinClient> {
    client: Arc<C>,
    wallets: Arc<SystemWallets>,
    parser: MessageParser,
    withdrawal_mode: WithdrawalScanMode,
}

impl BitcoinInscriptionIndexer {
    #[instrument(
        skip(client, wallets)
        target = "bitcoin_indexer"
    )]
    pub fn new(client: Arc<BitcoinClient>, wallets: Arc<SystemWallets>) -> Self {
        Self {
            parser: MessageParser::new(client.get_network()),
            client,
            wallets,
            withdrawal_mode: WithdrawalScanMode::default(),
        }
    }
}

impl<C: BitcoinOps> BitcoinInscriptionIndexer<C> {
    pub fn with_withdrawal_mode(mut self, mode: WithdrawalScanMode) -> Self {
        self.withdrawal_mode = mode;
        self
    }

    /// A retry must restore every role from its checkpoint, even if a later scan changed one.
    #[instrument(skip(self, wallets), target = "bitcoin_indexer")]
    pub fn update_system_wallets(&mut self, wallets: SystemWallets) {
        self.wallets = Arc::new(wallets);
    }

    async fn parse_block(
        &mut self,
        block_height: u32,
        block: &Block,
        messages: &mut Vec<FullInscriptionMessage>,
    ) -> BitcoinIndexerResult<()> {
        let block_hash = block.block_hash();
        let start = messages.len();

        // Keep governance, system and payment messages in their original group order.
        let governance = self.wallets.governance.script_pubkey();
        for tx in &block.txdata {
            if tx.output.iter().any(|out| out.script_pubkey == governance) {
                let updates = self.parser.parse_protocol_upgrade_transactions(tx, block_height);
                if !updates.is_empty() && self.spends_from_governance(tx).await? {
                    messages.extend(updates);
                }
            }
        }

        for tx in &block.txdata {
            if !tx.input.iter().any(|input| input.witness.len() >= parser::MIN_WITNESS_LENGTH) {
                continue;
            }
            if !tx.input.iter().any(|input| {
                self.parser.parse_p2wpkh(&input.witness).is_some_and(|sender| {
                    sender == self.wallets.sequencer || self.wallets.verifiers.contains(&sender)
                })
            }) {
                continue;
            }
            for mut message in
                self.parser.parse_system_transaction(tx, block_height, Some(&self.wallets))
            {
                if !self.is_valid_system_message(&message) {
                    continue;
                }
                match &mut message {
                    FullInscriptionMessage::ProofDAReference(proof) => {
                        proof.common.block_hash = Some(block_hash)
                    }
                    FullInscriptionMessage::ValidatorAttestation(vote) => {
                        vote.common.block_hash = Some(block_hash)
                    }
                    _ => {}
                }
                messages.push(message);
            }
        }

        self.collect_payments(block_height, block_hash, &block.txdata, messages).await?;
        debug!("Processed {} valid messages in block {}", messages.len() - start, block_height);
        Ok(())
    }

    async fn collect_payments(
        &self,
        height: u32,
        block_hash: BlockHash,
        transactions: &[BitcoinTransaction],
        messages: &mut Vec<FullInscriptionMessage>,
    ) -> BitcoinIndexerResult<()> {
        let bridge = self.wallets.bridge.script_pubkey();
        let mut parents = None;
        for (index, tx) in transactions.iter().enumerate() {
            if self.withdrawal_mode == WithdrawalScanMode::Required
                && MessageParser::is_withdrawal_candidate(tx)
            {
                let parents =
                    parents.get_or_insert_with(|| Self::withdrawal_parents(transactions, index));
                let prevouts = self.verified_withdrawal_prevouts(tx, parents).await?;
                if prevouts.iter().any(|(_, out)| out.script_pubkey == bridge) {
                    let Some(FullInscriptionMessage::BridgeWithdrawal(mut withdrawal)) =
                        self.parser.parse_op_return_withdrawal(tx, height, &self.wallets)
                    else {
                        return Err(BitcoinError::InvalidTransaction(format!(
                            "Bridge withdrawal {} in block {height} has incomplete metadata; scan halted",
                            tx.compute_txid(),
                        )).into());
                    };
                    withdrawal.input.prevouts = prevouts;
                    withdrawal.input.block_hash = Some(block_hash);
                    withdrawal.input.bridge_script_pubkey = Some(bridge.clone());
                    messages.push(FullInscriptionMessage::BridgeWithdrawal(withdrawal));
                }
            }

            let Some(vout) = tx.output.iter().position(|out| out.script_pubkey == bridge) else {
                continue;
            };
            for message in self.parser.deposits(tx, index, vout, height, &self.wallets) {
                if let FullInscriptionMessage::L1ToL2Message(deposit) = &message {
                    if Self::pays_bridge_amount(&tx.output, &bridge, deposit.amount) {
                        messages.push(message);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn get_state(&self) -> Arc<SystemWallets> {
        self.wallets.clone()
    }

    /// Only a successful read can rule out a vote for a locally known proof.
    pub async fn vote_batch_number(
        &mut self,
        proof_txid: &Txid,
    ) -> anyhow::Result<Option<L1BatchNumber>> {
        let proof = self
            .parse_transaction(proof_txid)
            .await
            .with_context(|| format!("Reading proof {proof_txid} for a Bitcoin vote"))?;
        let Some(FullInscriptionMessage::ProofDAReference(proof)) = proof.first() else {
            return Ok(None);
        };
        let batch_txid = proof.input.l1_batch_reveal_txid;
        let batch = self
            .parse_transaction(&batch_txid)
            .await
            .with_context(|| format!("Reading batch {batch_txid} for proof {proof_txid}"))?;
        Ok(match batch.first() {
            Some(FullInscriptionMessage::L1BatchDAReference(batch)) => Some(batch.input.l1_batch_index),
            _ => None,
        })
    }

    pub fn get_number_of_verifiers(&self) -> usize {
        self.wallets.verifiers.len()
    }

    pub async fn parse_transaction(
        &mut self,
        tx: &Txid,
    ) -> BitcoinIndexerResult<Vec<FullInscriptionMessage>> {
        let tx = self.client.get_transaction(tx).await?;
        Ok(self
            .parser
            .parse_system_transaction(&tx, 0, Some(&self.wallets)))
    }
}

impl<C: BitcoinOps> BitcoinInscriptionIndexer<C> {
    #[instrument(skip(self, message), target = "bitcoin_indexer")]
    fn is_valid_system_message(&self, message: &FullInscriptionMessage) -> bool {
        match message {
            FullInscriptionMessage::ValidatorAttestation(m) => m
                .common
                .p2wpkh_address
                .as_ref()
                .map_or(false, |addr| self.wallets.verifiers.contains(addr)),
            FullInscriptionMessage::L1BatchDAReference(m) => m
                .common
                .p2wpkh_address
                .as_ref()
                .map_or(false, |addr| addr == &self.wallets.sequencer),
            FullInscriptionMessage::ProofDAReference(m) => m
                .common
                .p2wpkh_address
                .as_ref()
                .map_or(false, |addr| addr == &self.wallets.sequencer),
            FullInscriptionMessage::SystemBootstrapping(_) => {
                debug!("SystemBootstrapping message is always valid");
                true
            }
            _ => false,
        }
    }

    #[instrument(skip(self, tx), target = "bitcoin_indexer")]
    async fn spends_from_governance(&self, tx: &BitcoinTransaction) -> BitcoinClientResult<bool> {
        let first_input = tx.input.first().map(|input| &input.previous_output);
        // Coinbase input spends no output: never governance.
        let Some(outpoint) = first_input.filter(|outpoint| !outpoint.is_null()) else {
            return Ok(false);
        };
        let parent = self.fetch_parent(outpoint).await?;
        let output = parent
            .tx_out(outpoint.vout as usize)
            .map_err(|_| BitcoinError::InvalidOutpoint(outpoint.to_string()))?;
        Ok(output.script_pubkey == self.wallets.governance.script_pubkey())
    }

    async fn fetch_parent(&self, outpoint: &OutPoint) -> BitcoinClientResult<BitcoinTransaction> {
        let parent =
            self.client.get_transaction(&outpoint.txid).await.map_err(|err| match err {
                BitcoinError::Rpc(message) => {
                    BitcoinError::Rpc(format!("Failed to fetch parent {outpoint}: {message}"))
                }
                other => other,
            })?;
        let actual = parent.compute_txid();
        if actual != outpoint.txid {
            return Err(BitcoinError::InvalidTransaction(format!(
                "Parent transaction ID mismatch for {outpoint}: got {actual}"
            )));
        }
        Ok(parent)
    }

    fn pays_bridge_amount(
        outputs: &[bitcoin::TxOut],
        bridge: &bitcoin::Script,
        amount: Amount,
    ) -> bool {
        outputs.iter()
            .filter(|output| output.script_pubkey.as_script() == bridge)
            .map(|output| output.value)
            .reduce(|total, value| total + value) == Some(amount)
    }

    fn withdrawal_parents(
        transactions: &[BitcoinTransaction],
        first: usize,
    ) -> WithdrawalParents<'_> {
        // Only index parents a candidate spends. Defer RPCs and output checks to input order.
        let mut parents = WithdrawalParents::new();
        for tx in
            transactions[first..].iter().filter(|tx| MessageParser::is_withdrawal_candidate(tx))
        {
            for input in &tx.input {
                parents.insert(input.previous_output.txid, None);
            }
        }
        for tx in transactions {
            if let Some(outputs) = parents.get_mut(&tx.compute_txid()) {
                *outputs = Some(Cow::Borrowed(&tx.output));
            }
        }
        parents
    }

    async fn verified_withdrawal_prevouts(
        &self,
        transaction: &BitcoinTransaction,
        parents: &mut WithdrawalParents<'_>,
    ) -> BitcoinClientResult<Vec<(OutPoint, bitcoin::TxOut)>> {
        let mut prevouts = Vec::with_capacity(transaction.input.len());
        // Coinbase input spends no output.
        for input in transaction.input.iter().filter(|input| !input.previous_output.is_null()) {
            let outpoint = input.previous_output;
            let parent = parents.entry(outpoint.txid).or_default();
            let outputs = match parent {
                Some(outputs) => outputs,
                None => parent.insert(Cow::Owned(self.fetch_parent(&outpoint).await?.output)),
            };
            let output = outputs.get(outpoint.vout as usize).ok_or_else(|| {
                BitcoinError::InvalidTransaction(format!(
                    "Withdrawal parent output {outpoint} unavailable"
                ))
            })?;
            prevouts.push((outpoint, output.clone()));
        }
        Ok(prevouts)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use crate::traits::MockBitcoinOps;
    use bitcoin::{
        absolute, block::Header, hashes::Hash, transaction, Address, Amount, Block, Network,
        OutPoint, ScriptBuf, Transaction, TxIn, TxMerkleNode, TxOut,
    };
    use mockall::predicate::*;
    use zksync_types::{
        protocol_version::{ProtocolSemanticVersion, VersionPatch},
        ProtocolVersionId, H256,
    };

    use super::*;
    use crate::types::{self, CommonFields, Vote};

    fn get_test_addr() -> Address {
        Address::from_str("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx")
            .unwrap()
            .require_network(Network::Testnet)
            .unwrap()
    }

    fn get_test_common_fields() -> CommonFields {
        CommonFields {
            schnorr_signature: bitcoin::taproot::Signature::from_slice(&[0; 64]).unwrap(),
            encoded_public_key: bitcoin::script::PushBytesBuf::from([0u8; 32]),
            block_height: 0,
            block_hash: None,
            tx_id: Txid::all_zeros(),
            p2wpkh_address: Some(get_test_addr()),
            tx_index: None,
            output_vout: None,
        }
    }

    fn get_indexer_with_mock(
        mock_client: MockBitcoinOps,
    ) -> BitcoinInscriptionIndexer<MockBitcoinOps> {
        let wallets = Arc::new(SystemWallets {
            bridge: get_test_addr(),
            sequencer: get_test_addr(),
            governance: get_test_addr(),
            verifiers: vec![],
        });

        BitcoinInscriptionIndexer {
            client: Arc::new(mock_client),
            parser: MessageParser::new(Network::Testnet),
            wallets,
            withdrawal_mode: WithdrawalScanMode::default(),
        }
    }

    impl BitcoinInscriptionIndexer<MockBitcoinOps> {
        async fn process_block(
            &mut self,
            block: &Block,
        ) -> BitcoinIndexerResult<Vec<FullInscriptionMessage>> {
            let mut messages = Vec::new();
            self.parse_block(42, block, &mut messages).await?;
            Ok(messages)
        }
    }

    fn test_block(txdata: Vec<Transaction>) -> Block {
        Block {
            header: Header {
                version: Default::default(),
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 0,
                bits: Default::default(),
                nonce: 0,
            },
            txdata,
        }
    }

    fn test_tx(input: Vec<TxIn>, output: Vec<TxOut>) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input,
            output,
        }
    }

    fn spend(previous_output: OutPoint) -> TxIn {
        TxIn { previous_output, ..TxIn::default() }
    }

    fn withdrawal_metadata(tags: &[u8]) -> TxOut {
        let mut data = b"VIA_WI\0".to_vec();
        for &tag in tags {
            data.extend_from_slice(&[tag; 10]);
        }
        TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return(
                bitcoin::script::PushBytesBuf::try_from(data).unwrap(),
            ),
        }
    }

    fn withdrawal_payment(parent: &Transaction, tags: &[u8]) -> Transaction {
        let recipient = TxOut {
            value: Amount::from_sat(9_000),
            script_pubkey: get_test_addr().script_pubkey(),
        };
        let mut outputs = vec![recipient; tags.len()];
        outputs.push(withdrawal_metadata(tags));
        test_tx(vec![spend(OutPoint::new(parent.compute_txid(), 0))], outputs)
    }

    fn parent_unavailable(_: &Txid) -> BitcoinClientResult<Transaction> {
        Err(types::BitcoinError::Rpc("parent unavailable".into()))
    }

    fn is_rpc_error<T>(result: &BitcoinIndexerResult<T>) -> bool {
        matches!(result, Err(types::IndexerError::BitcoinClientError(types::BitcoinError::Rpc(_))))
    }

    /// Fails the first lookup of this parent, then serves it on retry.
    fn flaky_parent_client(parent: Transaction) -> MockBitcoinOps {
        let txid = parent.compute_txid();
        let mut client = MockBitcoinOps::new();
        client.expect_get_transaction().with(eq(txid)).times(1).returning(parent_unavailable);
        client.expect_get_transaction().with(eq(txid)).times(1).return_once(move |_| Ok(parent));
        client
    }

    #[tokio::test]
    async fn source_inclusion_requires_block_scan_and_preserves_sender_authorization() {
        use bitcoin::{
            opcodes::{all, OP_FALSE},
            script::Builder,
            secp256k1::{Keypair, Secp256k1, SecretKey},
            taproot::LeafVersion,
            CompressedPublicKey, Witness,
        };

        let keypair =
            Keypair::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&[1; 32]).unwrap());
        let (internal_key, _) = keypair.x_only_public_key();
        let sender = Address::p2wpkh(&CompressedPublicKey(keypair.public_key()), Network::Testnet);
        let envelope = |message_type: &[u8]| {
            Builder::new()
                .push_slice(internal_key.serialize())
                .push_opcode(all::OP_CHECKSIG)
                .push_opcode(OP_FALSE)
                .push_opcode(all::OP_IF)
                .push_slice(b"via_inscription_protocol")
                .push_slice(bitcoin::script::PushBytesBuf::try_from(message_type.to_vec()).unwrap())
                .push_slice([7; 32])
        };
        let proof = envelope(types::PROOF_DA_REFERENCE_MSG.as_bytes())
            .push_slice(b"test-da")
            .push_slice(b"test-proof")
            .push_opcode(all::OP_ENDIF)
            .into_script();
        let vote = envelope(types::VALIDATOR_ATTESTATION_MSG.as_bytes())
            .push_int(1)
            .push_opcode(all::OP_ENDIF)
            .into_script();
        let mut control_block = vec![LeafVersion::TapScript.to_consensus()];
        control_block.extend(internal_key.serialize());
        let mut inputs: Vec<_> = [proof, vote]
            .into_iter()
            .map(|script| TxIn {
                witness: Witness::from_slice(&[
                    vec![0; 64],
                    script.into_bytes(),
                    control_block.clone(),
                ]),
                ..TxIn::default()
            })
            .collect();
        inputs.push(TxIn {
            witness: Witness::from_slice(&[vec![0; 64], keypair.public_key().serialize().to_vec()]),
            ..TxIn::default()
        });
        let transaction = test_tx(inputs, vec![]);
        let block = test_block(vec![transaction.clone()]);
        let scanned_hash = block.block_hash();
        let common = |message: FullInscriptionMessage| match message {
            FullInscriptionMessage::ProofDAReference(proof) => proof.common,
            FullInscriptionMessage::ValidatorAttestation(vote) => vote.common,
            other => panic!("unexpected source message: {other:?}"),
        };
        let parsed =
            MessageParser::new(Network::Testnet).parse_system_transaction(&transaction, 42, None);
        assert_eq!(parsed.len(), 2);
        for message in parsed {
            assert_eq!(common(message).block_hash, None);
        }
        for mode in [WithdrawalScanMode::Ignore, WithdrawalScanMode::Required] {
            let mut indexer =
                get_indexer_with_mock(MockBitcoinOps::new()).with_withdrawal_mode(mode);
            let wallets = Arc::make_mut(&mut indexer.wallets);
            wallets.sequencer = sender.clone();
            wallets.verifiers = vec![sender.clone()];
            let messages = indexer.process_block(&block).await.unwrap();
            assert_eq!(messages.len(), 2);
            for message in messages {
                let source = common(message);
                assert_eq!(
                    (source.block_height, source.block_hash),
                    (42, Some(scanned_hash))
                );
            }
            Arc::make_mut(&mut indexer.wallets).verifiers.clear();
            let messages = indexer.process_block(&block).await.unwrap();
            assert!(matches!(
                messages.as_slice(),
                [FullInscriptionMessage::ProofDAReference(_)]
            ));
        }
    }

    #[tokio::test]
    async fn withdrawal_modes_scope_missing_parent_and_spam_to_withdrawals() {
        let bridge = Address::p2tr(
            &bitcoin::secp256k1::Secp256k1::new(),
            bitcoin::XOnlyPublicKey::from_str(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
            None,
            Network::Testnet,
        );
        let ordinary = OutPoint::new(Txid::all_zeros(), 0);
        for (mode, previous_output, lookups) in [
            (WithdrawalScanMode::Ignore, ordinary, 0),
            (WithdrawalScanMode::Required, ordinary, 1),
            (WithdrawalScanMode::Required, OutPoint::null(), 0),
        ] {
            for malformed in [false, true] {
                let metadata = if malformed {
                    TxOut { value: Amount::ZERO, script_pubkey: ScriptBuf::new_op_return(b"VIA_WI") }
                } else {
                    withdrawal_metadata(&[1])
                };
                let mut candidate = test_tx(
                    vec![spend(previous_output)],
                    vec![
                        TxOut {
                            value: Amount::from_sat(100_000),
                            script_pubkey: bridge.script_pubkey(),
                        },
                        metadata,
                    ],
                );
                // Unrelated deposit on candidate and separate one survive withdrawal rejection.
                candidate.input[0].witness =
                    parser::tests::inscription_witness(&[0x83; 20], &[0; 20]);
                let deposit = test_tx(
                    vec![TxIn::default()],
                    vec![
                        TxOut {
                            value: Amount::from_sat(100_000),
                            script_pubkey: bridge.script_pubkey(),
                        },
                        TxOut {
                            value: Amount::ZERO,
                            script_pubkey: ScriptBuf::new_op_return([0x81; 20]),
                        },
                    ],
                );
                let block = test_block(vec![candidate, deposit]);
                let mut client = MockBitcoinOps::new();
                client.expect_get_transaction().times(lookups).returning(parent_unavailable);
                let mut indexer = get_indexer_with_mock(client).with_withdrawal_mode(mode);
                Arc::make_mut(&mut indexer.wallets).bridge = bridge.clone();
                let result = indexer.process_block(&block).await;
                if lookups == 1 {
                    assert!(is_rpc_error(&result));
                } else {
                    let messages = result.unwrap();
                    let receivers: Vec<_> = messages
                        .iter()
                        .map(|message| {
                            let FullInscriptionMessage::L1ToL2Message(deposit) = message else {
                                panic!("expected only deposits, got {message:?}");
                            };
                            deposit.input.receiver_l2_address
                        })
                        .collect();
                    assert_eq!(
                        receivers,
                        vec![
                            zksync_types::Address::repeat_byte(0x83),
                            zksync_types::Address::repeat_byte(0x81)
                        ]
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn same_block_parents_preserve_verified_mixed_input_payments_without_rpc() {
        let parent = test_tx(
            vec![TxIn::default()],
            vec![
                TxOut { value: Amount::from_sat(10_000), script_pubkey: ScriptBuf::new() },
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
            ],
        );
        let payment = test_tx(
            [0, 1]
                .into_iter()
                .map(|vout| spend(OutPoint::new(parent.compute_txid(), vout)))
                .collect(),
            vec![
                TxOut {
                    value: Amount::from_sat(19_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
                withdrawal_metadata(&[1]),
            ],
        );
        let block = test_block(vec![parent.clone(), payment.clone()]);
        let mut client = MockBitcoinOps::new();
        client.expect_get_transaction().times(0);
        let mut indexer = get_indexer_with_mock(client);
        let messages = indexer.process_block(&block).await.unwrap();
        let [FullInscriptionMessage::BridgeWithdrawal(observation)] = messages.as_slice() else {
            panic!("expected complete mixed-input observation, got {messages:?}");
        };
        assert_eq!(observation.input.transaction, payment);
        assert_eq!(observation.common.tx_id, payment.compute_txid());
        assert_eq!(
            observation.input.prevouts,
            payment
                .input
                .iter()
                .zip(&parent.output)
                .map(|(input, output)| (input.previous_output, output.clone()))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn payments_share_one_remote_parent_and_keep_each_input_in_order() {
        let mut parent = test_tx(
            vec![TxIn::default()],
            vec![
                TxOut { value: Amount::from_sat(2_000), script_pubkey: ScriptBuf::new() },
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
            ],
        );
        parent.input[0].script_sig = ScriptBuf::from_bytes(vec![0x51]);
        parent.input[0].witness.push([7]);
        let txid = parent.compute_txid();
        let mut first = withdrawal_payment(&parent, &[1]);
        first.input[0].previous_output.vout = 1;
        let mut second = withdrawal_payment(&first, &[2]);
        second.input.push(spend(OutPoint::new(txid, 0)));
        let expected = [
            vec![(OutPoint::new(txid, 1), parent.output[1].clone())],
            vec![
                (OutPoint::new(first.compute_txid(), 0), first.output[0].clone()),
                (OutPoint::new(txid, 0), parent.output[0].clone()),
            ],
        ];
        let mut client = MockBitcoinOps::new();
        client.expect_get_transaction().with(eq(txid)).times(1).return_once(move |_| Ok(parent));
        let mut indexer = get_indexer_with_mock(client);
        let block = test_block(vec![first, second]);
        let messages = indexer.process_block(&block).await.unwrap();
        assert_eq!(messages.len(), expected.len());
        for (message, prevouts) in messages.iter().zip(expected) {
            let FullInscriptionMessage::BridgeWithdrawal(payment) = message else {
                panic!("expected withdrawal, got {message:?}");
            };
            assert_eq!(payment.input.prevouts, prevouts);
        }
    }

    #[tokio::test]
    async fn withdrawal_stops_at_the_first_wrong_parent_or_missing_output() {
        let parent = test_tx(
            vec![TxIn::default()],
            vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: get_test_addr().script_pubkey(),
            }],
        );
        let mut wrong = parent.clone();
        wrong.output[0].value = Amount::ZERO;
        let txid = parent.compute_txid();
        for (vout, reply, reason) in [(0, wrong, "ID mismatch"), (1, parent, "unavailable")] {
            let outpoint = OutPoint::new(txid, vout);
            let mut payment = withdrawal_payment(&reply, &[1]);
            payment.input = vec![spend(outpoint), spend(OutPoint::new(Txid::all_zeros(), 0))];
            let mut client = MockBitcoinOps::new();
            client.expect_get_transaction().with(eq(txid)).times(1).return_once(move |_| Ok(reply));
            let mut indexer = get_indexer_with_mock(client);
            let error = indexer.process_block(&test_block(vec![payment])).await.unwrap_err();
            let error = error.to_string();
            assert!(error.contains(reason) && error.contains(&outpoint.to_string()), "{error}");
        }
    }

    #[tokio::test]
    async fn missing_second_parent_defers_both_payments_and_retry_keeps_every_output() {
        let funding = |sats| {
            test_tx(
                vec![TxIn::default()],
                vec![TxOut {
                    value: Amount::from_sat(sats),
                    script_pubkey: get_test_addr().script_pubkey(),
                }],
            )
        };
        let first = funding(20_000);
        let second = funding(70_000);
        // Tag 1 recurs across transactions with identical recipients and amounts.
        let tags: [&[u8]; 2] = [&[2, 1], &[4, 3, 6, 5, 1, 7, 8]];
        let payments = [withdrawal_payment(&first, tags[0]), withdrawal_payment(&second, tags[1])];
        let block = test_block(payments.to_vec());
        let block_hash = block.block_hash();
        let mut client = flaky_parent_client(second.clone());
        client
            .expect_get_transaction()
            .with(eq(first.compute_txid()))
            .times(2)
            .return_const(Ok(first.clone()));
        let mut indexer = get_indexer_with_mock(client);
        let result = indexer.process_block(&block).await;
        assert!(is_rpc_error(&result));
        let error = result.unwrap_err().to_string();
        assert!(error.contains(&payments[1].input[0].previous_output.to_string()), "{error}");
        assert!(error.contains("parent unavailable"), "{error}");

        let messages = indexer.process_block(&block).await.unwrap();
        assert_eq!(messages.len(), payments.len());
        for (i, parent) in [first, second].iter().enumerate() {
            let FullInscriptionMessage::BridgeWithdrawal(observation) = &messages[i] else {
                panic!("expected bridge payment {i}");
            };
            let input = &observation.input;
            assert_eq!(input.transaction, payments[i]);
            assert_eq!(input.block_hash, Some(block_hash));
            assert_eq!(
                input.prevouts,
                [(payments[i].input[0].previous_output, parent.output[0].clone())]
            );
            assert_eq!(input.withdrawals.len(), tags[i].len());
            for (vout, withdrawal) in input.withdrawals.iter().enumerate() {
                assert_eq!(withdrawal.vout as usize, vout);
                assert_eq!(withdrawal.l2_meta.l2_id, hex::encode([tags[i][vout]; 10]));
                assert_eq!(withdrawal.value, payments[i].output[vout].value);
            }
        }
    }

    fn sequencer_update(previous_output: OutPoint) -> Transaction {
        test_tx(
            vec![spend(previous_output)],
            vec![
                TxOut {
                    value: Amount::from_sat(1_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::new_op_return(
                        bitcoin::script::PushBytesBuf::try_from(
                            format!("VIA_PROTOCOL:SEQ:{}", get_test_addr()).into_bytes(),
                        )
                        .unwrap(),
                    ),
                },
            ],
        )
    }

    #[tokio::test]
    async fn governance_requires_the_referenced_parent_and_output() {
        let parent = sequencer_update(OutPoint::new(Txid::all_zeros(), 0));
        let mut wrong_parent = parent.clone();
        wrong_parent.output[0].value = Amount::from_sat(2_000);
        let txid = parent.compute_txid();

        for (vout, reply) in [(0, wrong_parent), (2, parent)] {
            let outpoint = OutPoint::new(txid, vout);
            let update = sequencer_update(outpoint);
            let mut client = MockBitcoinOps::new();
            let block = test_block(vec![update]);
            client.expect_get_transaction().with(eq(txid)).return_once(move |_| Ok(reply));
            let mut indexer = get_indexer_with_mock(client);
            let error = indexer.process_block(&block).await.unwrap_err();
            assert!(error.to_string().contains(&outpoint.to_string()), "{error}");
        }
    }

    #[tokio::test]
    async fn governance_lookup_error_defers_scan_and_coinbase_needs_no_lookup() {
        let parent = sequencer_update(OutPoint::new(Txid::all_zeros(), 0));
        let governance_input = OutPoint::new(parent.compute_txid(), 0);
        // Funding output pays non-governance script: sender never held governance coins.
        let mut funding = sequencer_update(OutPoint::new(Txid::all_zeros(), 1));
        funding.output[0].script_pubkey = ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::all_zeros());
        let funding_txid = funding.compute_txid();
        let outsider = sequencer_update(OutPoint::new(funding_txid, 0));
        let block = test_block(vec![
            sequencer_update(OutPoint::null()),
            outsider,
            sequencer_update(governance_input),
        ]);
        let mut client = flaky_parent_client(parent);
        client
            .expect_get_transaction()
            .with(eq(funding_txid))
            .times(2)
            .returning(move |_| Ok(funding.clone()));
        let mut indexer = get_indexer_with_mock(client);
        assert!(is_rpc_error(&indexer.process_block(&block).await));
        let messages = indexer.process_block(&block).await.unwrap();
        let [FullInscriptionMessage::UpdateSequencer(update)] = messages.as_slice() else {
            panic!("expected one governance message, got {messages:?}");
        };
        assert_eq!(update.input.inputs, vec![governance_input]);
    }

    #[tokio::test]
    async fn third_party_metadata_does_not_create_a_bridge_observation() {
        let parent = test_tx(
            vec![TxIn::default()],
            vec![
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: Amount::from_sat(1_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
            ],
        );
        let mut tx = withdrawal_payment(&parent, &[1]);
        let mut client = MockBitcoinOps::new();
        client
            .expect_get_transaction()
            .times(2)
            .returning(move |_| Ok(parent.clone()));
        let indexer = get_indexer_with_mock(client);
        let hash = BlockHash::all_zeros();
        let mut messages = Vec::new();
        indexer.collect_payments(42, hash, std::slice::from_ref(&tx), &mut messages).await.unwrap();
        assert!(messages.is_empty());
        tx.input.push(spend(OutPoint::new(tx.input[0].previous_output.txid, 1)));
        indexer.collect_payments(42, hash, &[tx], &mut messages).await.unwrap();
        let [FullInscriptionMessage::BridgeWithdrawal(mixed)] = messages.as_slice() else {
            panic!("expected one withdrawal with a bridge input");
        };
        assert_eq!(mixed.input.block_hash, Some(hash));
        assert_eq!(mixed.input.prevouts.len(), 2);
        assert_eq!(
            mixed.input.bridge_script_pubkey,
            Some(get_test_addr().script_pubkey())
        );
    }

    #[tokio::test]
    async fn malformed_bridge_metadata_defers_but_unrelated_metadata_does_not() {
        for bridge_spend in [true, false] {
            let parent = test_tx(
                vec![TxIn::default()],
                vec![TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: if bridge_spend {
                        get_test_addr().script_pubkey()
                    } else {
                        ScriptBuf::new()
                    },
                }],
            );
            let payment = test_tx(
                vec![spend(OutPoint::new(parent.compute_txid(), 0))],
                vec![TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::new_op_return(b"VIA_WI"),
                }],
            );
            let block = test_block(vec![payment]);
            let mut client = MockBitcoinOps::new();
            client
                .expect_get_transaction()
                .returning(move |_| Ok(parent.clone()));
            let mut indexer = get_indexer_with_mock(client);
            let result = indexer.process_block(&block).await;
            if bridge_spend {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn valid_deposit_keeps_its_position_among_malformed_transactions() {
        let start_block = 1;
        let end_block = 3;

        let mut op_return_script = vec![0x6a, 0x13];
        op_return_script.extend([0x55; 19]);
        let malformed_transaction = test_tx(
            vec![TxIn::default()],
            vec![
                TxOut {
                    value: Amount::from_sat(100_000),
                    script_pubkey: get_test_addr().script_pubkey(),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::from_bytes(op_return_script),
                },
            ],
        );
        let mut valid_transaction = malformed_transaction.clone();
        valid_transaction.output[1].script_pubkey = ScriptBuf::new_op_return([0x81; 20]);
        let mut malformed_receiver = malformed_transaction.clone();
        malformed_receiver.input[0].witness =
            parser::tests::inscription_witness(&[0x55; 19], &[0; 20]);
        let mut malformed_withdrawal = malformed_transaction.clone();
        malformed_withdrawal.output[1].script_pubkey = ScriptBuf::new_op_return(b"VIA_WI");
        let unrelated_parent = test_tx(
            vec![TxIn::default()],
            vec![TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: ScriptBuf::new(),
            }],
        );
        malformed_withdrawal.input[0].previous_output = OutPoint {
            txid: unrelated_parent.compute_txid(),
            vout: 0,
        };

        let mock_block = test_block(vec![
            malformed_transaction,
            malformed_receiver,
            malformed_withdrawal,
            valid_transaction,
        ]);

        let mut mock_client = MockBitcoinOps::new();
        mock_client
            .expect_get_transaction()
            .returning(move |_| Ok(unrelated_parent.clone()));
        mock_client
            .expect_get_network()
            .returning(|| Network::Testnet);

        let mut indexer = get_indexer_with_mock(mock_client);
        let mut messages = Vec::new();
        for height in start_block..=end_block {
            indexer.parse_block(height, &mock_block, &mut messages).await.unwrap();
        }
        assert_eq!(messages.len(), 3);
        for (message, block_height) in messages.iter().zip([1, 2, 3]) {
            let FullInscriptionMessage::L1ToL2Message(deposit) = message else {
                panic!("expected an L1-to-L2 deposit, got {message:?}");
            };
            assert_eq!(deposit.input.receiver_l2_address.as_bytes(), &[0x81; 20]);
            assert_eq!(deposit.amount, Amount::from_sat(100_000));
            assert_eq!(deposit.common.block_height, block_height);
            assert_eq!(deposit.common.tx_index, Some(3));
            assert_eq!(deposit.common.output_vout, Some(0));
        }
    }

    #[tokio::test]
    async fn test_is_valid_message() {
        let indexer = get_indexer_with_mock(MockBitcoinOps::new());

        let validator_attestation =
            FullInscriptionMessage::ValidatorAttestation(types::ValidatorAttestation {
                common: get_test_common_fields(),
                input: types::ValidatorAttestationInput {
                    reference_txid: Txid::all_zeros(),
                    attestation: Vote::Ok,
                },
            });
        assert!(!indexer.is_valid_system_message(&validator_attestation));

        let l1_batch_da_reference =
            FullInscriptionMessage::L1BatchDAReference(types::L1BatchDAReference {
                common: CommonFields {
                    schnorr_signature: bitcoin::taproot::Signature::from_slice(&[0; 64]).unwrap(),
                    encoded_public_key: bitcoin::script::PushBytesBuf::from([0u8; 32]),
                    block_height: 0,
                    block_hash: None,
                    tx_id: Txid::all_zeros(),
                    p2wpkh_address: Some(get_test_addr()),
                    tx_index: None,
                    output_vout: None,
                },
                input: types::L1BatchDAReferenceInput {
                    l1_batch_hash: zksync_basic_types::H256::zero(),
                    l1_batch_index: zksync_types::L1BatchNumber(0),
                    da_identifier: "test".to_string(),
                    blob_id: "test".to_string(),
                    prev_l1_batch_hash: zksync_basic_types::H256::zero(),
                },
            });
        // We didn't vote for the sequencer yet, so this message is invalid
        assert!(indexer.is_valid_system_message(&l1_batch_da_reference));

        let system_bootstrapping =
            FullInscriptionMessage::SystemBootstrapping(types::SystemBootstrapping {
                common: get_test_common_fields(),
                input: types::SystemBootstrappingInput {
                    start_block_height: 0,
                    bridge_musig2_address: indexer.wallets.bridge.clone().as_unchecked().to_owned(),
                    verifier_p2wpkh_addresses: vec![],
                    bootloader_hash: H256::zero(),
                    abstract_account_hash: H256::zero(),
                    governance_address: indexer
                        .wallets
                        .governance
                        .clone()
                        .as_unchecked()
                        .to_owned(),
                    protocol_version: ProtocolSemanticVersion::new(
                        ProtocolVersionId::Version28,
                        VersionPatch(0),
                    ),
                    snark_wrapper_vk_hash: H256::zero(),
                    sequencer_address: indexer.wallets.sequencer.clone().as_unchecked().to_owned(),
                    evm_emulator_hash: H256::zero(),
                },
            });
        assert!(indexer.is_valid_system_message(&system_bootstrapping));
    }

    #[test]
    fn deposit_amount_must_match_all_bridge_outputs() {
        let bridge = get_test_addr().script_pubkey();
        let value = Amount::from_sat(1000);
        let payment = TxOut { value, script_pubkey: bridge.clone() };
        let other = TxOut { value, script_pubkey: ScriptBuf::new() };
        let pays = BitcoinInscriptionIndexer::<MockBitcoinOps>::pays_bridge_amount;
        assert!(pays(&[payment.clone(), other.clone()], &bridge, value));
        assert!(!pays(&[payment.clone(), payment], &bridge, value));
        assert!(!pays(&[other], &bridge, Amount::ZERO));
    }
}
