use anyhow::Context as _;
use via_btc_client::types::SystemContractUpgradeProposalInput;
use via_verifier_dal::{Connection, DalError, Verifier, VerifierDal};
use via_verifier_types::protocol_version::get_sequencer_version;
use zksync_types::via_protocol_upgrade::ViaProtocolUpgrade;

use crate::metrics::{InscriptionStage, ScanProgress};

pub(crate) async fn process_upgrades(
    storage: &mut Connection<'_, Verifier>,
    upgrades: Vec<SystemContractUpgradeProposalInput>,
    progress: &mut ScanProgress,
) -> anyhow::Result<()> {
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
        progress.insert(InscriptionStage::Upgrade, version.minor as usize);
    }
    Ok(())
}
