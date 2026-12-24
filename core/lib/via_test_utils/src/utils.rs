use std::{collections::HashMap, str::FromStr};

use bitcoin::{hashes::Hash, key::rand, ScriptBuf, TxOut};
use rand::Rng;
use via_btc_client::types::{BitcoinAddress, BitcoinTxid};
use zksync_types::{
    protocol_version::{ProtocolSemanticVersion, VersionPatch},
    via_bootstrap::BootstrapState,
    via_wallet::SystemWallets,
    ProtocolVersionId, H256,
};

/// Verifier 1 address
pub fn test_verifier_add_1() -> BitcoinAddress {
    BitcoinAddress::from_str("bcrt1qw2mvkvm6alfhe86yf328kgvr7mupdx4vln7kpv")
        .unwrap()
        .assume_checked()
}

/// Verifier 2 address
pub fn test_verifier_add_2() -> BitcoinAddress {
    BitcoinAddress::from_str("bcrt1qk8mkhrmgtq24nylzyzejznfzws6d98g4kmuuh4")
        .unwrap()
        .assume_checked()
}

/// Verifier 3 address
pub fn test_verifier_add_3() -> BitcoinAddress {
    BitcoinAddress::from_str("bcrt1q23lgaa90s85jvtl6dsrkvn0g949cwjkwuyzwdm")
        .unwrap()
        .assume_checked()
}

pub fn test_wallets() -> SystemWallets {
    let proposed_sequencer =
        BitcoinAddress::from_str("bcrt1qx2lk0unukm80qmepjp49hwf9z6xnz0s73k9j56")
            .unwrap()
            .assume_checked();
    SystemWallets {
        sequencer: proposed_sequencer,
        bridge: BitcoinAddress::from_str(
            "bcrt1p3s7m76wp5seprjy4gdxuxrr8pjgd47q5s8lu9vefxmp0my2p4t9qh6s8kq",
        )
        .unwrap()
        .assume_checked(),
        governance: BitcoinAddress::from_str(
            "bcrt1q92gkfme6k9dkpagrkwt76etkaq29hvf02w5m38f6shs4ddpw7hzqp347zm",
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
