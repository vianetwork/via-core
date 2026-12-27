use std::{str::FromStr, sync::Arc};

use anyhow::Context;
use bitcoin::Txid;
use zksync_config::configs::via_consensus::ViaGenesisConfig;
use zksync_types::{
    btc_block::ScanCheckpoint, via_bootstrap::BootstrapState, via_wallet::SystemWallets,
};

use crate::{
    client::{BitcoinClient, Branch},
    traits::BitcoinOps,
    types::FullInscriptionMessage,
};

#[derive(Debug, Clone)]
pub struct ViaBootstrap {
    pub config: ViaGenesisConfig,
    pub client: Arc<BitcoinClient>,
}

impl ViaBootstrap {
    pub fn new(client: Arc<BitcoinClient>, config: ViaGenesisConfig) -> Self {
        Self { client, config }
    }

    pub async fn process_bootstrap_messages(
        &self,
    ) -> anyhow::Result<(BootstrapState, ScanCheckpoint)> {
        let mut branch = Branch::default();
        let state = self.read_state(&mut branch).await?;
        let block = self.client.block_at(state.starting_block_number).await?;
        let checkpoint = self.client.bind_inclusions(&mut branch, block).await?;
        Ok((state, checkpoint))
    }

    /// Read the mined bootstrap without walking to its start height, which can be thousands of blocks away.
    /// Only a store that already holds the blocks between them can rely on this.
    pub async fn mined_state(&self) -> anyhow::Result<BootstrapState> {
        self.read_state(&mut Branch::default()).await
    }

    async fn read_state(&self, branch: &mut Branch) -> anyhow::Result<BootstrapState> {
        let network = self.client.get_network();

        let bootstrap_txid = self
            .config
            .bootstrap_txids
            .first()
            .ok_or_else(|| anyhow::anyhow!("Bootstrap transaction not found"))?;

        let txid = Txid::from_str(bootstrap_txid)?;
        let (_, messages) = self
            .client
            .mined_messages(branch, txid, None)
            .await
            .context("Cannot verify Bitcoin bootstrap")?;
        let Some(FullInscriptionMessage::SystemBootstrapping(state)) = messages.into_iter().next()
        else {
            anyhow::bail!("Invalid Bitcoin bootstrap message");
        };

        let input = state.input;
        let verifiers = input
            .verifier_p2wpkh_addresses
            .into_iter()
            .map(|addr| addr.require_network(network))
            .collect::<Result<_, _>>()?;
        let bootstrap_state = BootstrapState {
            wallets: SystemWallets {
                sequencer: input.sequencer_address.require_network(network)?,
                bridge: input.bridge_musig2_address.require_network(network)?,
                governance: input.governance_address.require_network(network)?,
                verifiers,
            },
            bootstrap_tx_id: state.common.tx_id,
            starting_block_number: input.start_block_height,
            bootloader_hash: input.bootloader_hash,
            abstract_account_hash: input.abstract_account_hash,
            snark_wrapper_vk_hash: input.snark_wrapper_vk_hash,
            evm_emulator_hash: input.evm_emulator_hash,
            protocol_version: input.protocol_version,
        };

        bootstrap_state.validate()?;
        Ok(bootstrap_state)
    }
}
