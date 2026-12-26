use anyhow::Context as _;
use via_btc_client::{
    client::BitcoinClient, indexer::MessageParser, traits::BitcoinOps,
    types::FullInscriptionMessage,
};
use via_verifier_dal::{Connection, DalError, Verifier, VerifierDal};
use via_verifier_types::protocol_version::get_sequencer_version;
use zksync_types::via_protocol_upgrade::ViaProtocolUpgrade;

use crate::metrics::{InscriptionStage, METRICS};

pub(crate) async fn process_upgrades(
    storage: &mut Connection<'_, Verifier>,
    msgs: &[FullInscriptionMessage],
    client: &BitcoinClient,
) -> anyhow::Result<()> {
    let mut parser = MessageParser::new(client.get_network());
    let mut upgrades = Vec::new();
    for msg in msgs {
        let FullInscriptionMessage::SystemContractUpgrade(approval) = msg else {
            continue;
        };
        let id = approval.input.proposal_tx_id;
        let proposal_tx = client
            .get_transaction(&id)
            .await
            .with_context(|| format!("Failed to fetch protocol upgrade transaction {id}"))?;
        let messages =
            parser.parse_system_transaction(&proposal_tx, approval.common.block_height, None);
        for message in messages {
            let FullInscriptionMessage::SystemContractUpgradeProposal(proposal) = message else {
                continue;
            };
            upgrades.push(proposal.input);
        }
    }

    for input in upgrades {
        let version = input.version;
        let registered = storage
            .via_protocol_versions_dal()
            .latest_semantic_version()
            .await
            .map_err(DalError::generalize)?
            .context("Missing registered Via protocol version")?;
        if !ViaProtocolUpgrade::should_stage(registered, version)?
            || version < get_sequencer_version()
        {
            tracing::info!("Ignoring older or registered protocol upgrade {version}");
            continue;
        }
        let hash =
            ViaProtocolUpgrade::default().get_canonical_tx_hash(version, input.system_contracts)?;
        storage
            .via_protocol_versions_dal()
            .save_protocol_version(
                version,
                input.bootloader_code_hash.as_bytes(),
                input.default_account_code_hash.as_bytes(),
                hash.as_bytes(),
                input.recursion_scheduler_level_vk_hash.as_bytes(),
            )
            .await
            .map_err(DalError::generalize)?;
        METRICS.inscriptions_processed[&InscriptionStage::Upgrade].set(version.minor as usize);
    }
    Ok(())
}
