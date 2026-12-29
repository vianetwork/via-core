use bitcoin::Txid;
use zksync_basic_types::{protocol_version::ProtocolSemanticVersion, H256};

use crate::via_wallet::{SystemWallets, WalletRole};

#[derive(Debug, Clone)]
pub struct BootstrapState {
    pub wallets: SystemWallets,
    pub bootstrap_tx_id: Txid,
    pub starting_block_number: u32,
    pub bootloader_hash: H256,
    pub abstract_account_hash: H256,
    pub snark_wrapper_vk_hash: H256,
    pub evm_emulator_hash: H256,
    pub protocol_version: ProtocolSemanticVersion,
}

impl BootstrapState {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !WalletRole::Sequencer.accepts(&self.wallets.sequencer) {
            anyhow::bail!("Sequencer must be P2WPKH");
        }

        if !WalletRole::Bridge.accepts(&self.wallets.bridge) {
            anyhow::bail!("Bridge must be Taproot");
        }

        if !WalletRole::Gov.accepts(&self.wallets.governance) {
            anyhow::bail!("Governance must be P2WSH or P2WPKH");
        }

        if !self.wallets.verifiers.iter().all(|address| WalletRole::Verifier.accepts(address)) {
            anyhow::bail!("All verifiers must be P2WPKH");
        }

        if self.starting_block_number == 0 {
            anyhow::bail!("Starting block number must be > 0");
        }

        Ok(())
    }
}
