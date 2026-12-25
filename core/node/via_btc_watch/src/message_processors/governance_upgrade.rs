use anyhow::Context as _;
use via_btc_client::{
    client::BitcoinClient, indexer::MessageParser, traits::BitcoinOps,
    types::FullInscriptionMessage,
};
use zksync_dal::{Connection, Core, CoreDal, DalError};
use zksync_types::{via_protocol_upgrade::ViaProtocolUpgrade, ProtocolUpgrade};

use crate::metrics::{InscriptionStage, METRICS};

pub(crate) async fn process_upgrades(
    storage: &mut Connection<'_, Core>,
    msgs: &[FullInscriptionMessage],
    client: &BitcoinClient,
) -> anyhow::Result<()> {
    if !msgs
        .iter()
        .any(|message| matches!(message, FullInscriptionMessage::SystemContractUpgrade(_)))
    {
        return Ok(());
    }
    let latest_committed_version = storage
        .protocol_versions_dal()
        .latest_semantic_version()
        .await
        .map_err(DalError::generalize)?
        .context("expected some version to be present in DB")?;
    let mut message_parser = MessageParser::new(client.get_network());
    let mut upgrades = Vec::new();
    for msg in msgs {
        let FullInscriptionMessage::SystemContractUpgrade(approval) = msg else {
            continue;
        };
        let proposal_id = approval.input.proposal_tx_id;
        let proposal_tx = client.get_transaction(&proposal_id).await.with_context(|| {
            format!("Failed to fetch protocol upgrade transaction {proposal_id}")
        })?;
        for message in message_parser.parse_system_transaction(
            &proposal_tx,
            approval.common.block_height,
            None,
        ) {
            let FullInscriptionMessage::SystemContractUpgradeProposal(proposal) = message else {
                continue;
            };
            let input = proposal.input;
            if input.version <= latest_committed_version {
                tracing::info!("Upgrade {} already processed", input.version);
                continue;
            }
            tracing::info!("Received protocol upgrade {}", input.version);
            let tx = ViaProtocolUpgrade::default()
                .create_protocol_upgrade_tx(input.version, input.system_contracts)?;
            let upgrade = ProtocolUpgrade {
                version: input.version,
                bootloader_code_hash: Some(input.bootloader_code_hash),
                default_account_code_hash: Some(input.default_account_code_hash),
                evm_emulator_code_hash: input.evm_emulator_code_hash,
                tx: Some(tx),
                timestamp: 0,
                verifier_address: None,
                verifier_params: None,
            };
            upgrades.push((upgrade, input.recursion_scheduler_level_vk_hash));
        }
    }

    // Read the version again because an earlier upgrade in this scan may have changed it.
    // Adapted from ZKsync Era's upgrade loop with Via's key hash and minor-only upgrade identity.
    // https://github.com/matter-labs/zksync-era/blob/5a48e1026260024c6ae2b4d1100ee9b798a83e8d/core/node/eth_watch/src/event_processors/decentralized_upgrades.rs#L88-L124
    for (upgrade, recursion_scheduler_level_vk_hash) in upgrades {
        let latest_semantic_version = storage
            .protocol_versions_dal()
            .latest_semantic_version()
            .await
            .map_err(DalError::generalize)?
            .context("expected some version to be present in DB")?;

        if ViaProtocolUpgrade::should_stage(latest_semantic_version, upgrade.version)? {
            let latest_version = storage
                .protocol_versions_dal()
                .get_protocol_version_with_latest_patch(latest_semantic_version.minor)
                .await
                .map_err(DalError::generalize)?
                .with_context(|| {
                    format!("expected minor version {} to be present in DB", latest_semantic_version.minor as u16)
                })?;

            let new_version =
                latest_version.apply_upgrade(upgrade, Some(recursion_scheduler_level_vk_hash));

            storage
                .protocol_versions_dal()
                .save_protocol_version_with_tx(&new_version)
                .await
                .map_err(DalError::generalize)?;

            METRICS.inscriptions_processed[&InscriptionStage::Upgrade]
                .set(new_version.version.minor as usize);
        }
    }
    Ok(())
}
