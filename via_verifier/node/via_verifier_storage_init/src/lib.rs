use std::sync::Arc;

use anyhow::ensure;
use bitcoin::blockdata::constants::genesis_block;
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{BitcoinClient, HEAD_MAX_AGE},
    traits::BitcoinOps,
};
use via_verifier_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    via_store_mode_dal::StoreMode,
    ConnectionPool, Verifier, VerifierDal,
};
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};
use zksync_types::{via_wallet::SystemWallets, H256};

const MODULE: &str = "via_btc_watch";

pub async fn initialize_storage(
    pool: ConnectionPool<Verifier>,
    client: Arc<BitcoinClient>,
    via_genesis_config: ViaGenesisConfig,
    config: ViaBtcWatchConfig,
    proof_verification_dev_mode: bool,
) -> anyhow::Result<SystemWallets> {
    // The first answer also proves that Bitcoin serves the configured network, which this store records.
    client.head(HEAD_MAX_AGE).await?;
    let network = client.get_network();
    let genesis_hash = genesis_block(network).block_hash();
    if pool
        .connection()
        .await?
        .via_store_mode_dal()
        .ensure_proof_verification_mode(&StoreMode {
            proof_verification_dev_mode,
            bitcoin_network: network.to_string(),
            bitcoin_genesis_hash: genesis_hash.to_string(),
        })
        .await?
    {
        tracing::warn!(
            "Verifier store adopted verdicts written before proof verification was enforced. \
             Rows up to via_verifier_store_mode.designated_after_votable_id are unproven legacy results."
        );
    }

    let period = config.poll_interval();
    let result = resume_or_bootstrap(&pool, client, via_genesis_config, config).await;
    ViaIndexerDal::confirm_startup_stop(&pool, period, result).await
}

async fn resume_or_bootstrap(
    pool: &ConnectionPool<Verifier>,
    client: Arc<BitcoinClient>,
    via_genesis_config: ViaGenesisConfig,
    config: ViaBtcWatchConfig,
) -> anyhow::Result<SystemWallets> {
    let mut storage = pool.connection().await?;
    let mut tx = BTC_WATCH_OWNER.begin(&mut storage).await?;
    let positions = tx.via_indexer_dal().watch_positions().await?;
    let initialized =
        tx.via_protocol_versions_dal().latest_protocol_semantic_version().await?.is_some();
    let pending = tx.via_l1_block_dal().has_reorg_in_progress().await?;
    if let Some(positions) = positions {
        let first_replaced = pending.map(|(height, _)| height);
        // Payment evidence can be ahead of the proofs and must also remain active.
        // Tasks still open with the wallets at the proof position.
        let checked = async {
            for saved in positions.iter() {
                client.check_restart(saved, &config, first_replaced).await?;
            }
            anyhow::Ok(positions.proof)
        }
        .await;
        let wallets = ViaIndexerDal::resume_watch(tx, checked).await?;
        ensure!(initialized, "Missing verifier protocol version at the Bitcoin checkpoint");
        return Ok(wallets);
    }

    ensure!(
        !initialized
            && pending.is_none()
            && tx.via_l1_block_dal().get_last_l1_block().await?.is_none(),
        "Verifier state exists without a Bitcoin checkpoint. Preserve the store and reconcile."
    );
    tx.via_indexer_dal().ensure_watch_coverage(None).await?;
    let bootstrap = ViaBootstrap::new(client, via_genesis_config);
    let (state, position) = bootstrap.process_bootstrap_messages().await?;
    tx.via_protocol_versions_dal()
        .save_protocol_version(
            state.protocol_version,
            state.bootloader_hash.as_bytes(),
            state.abstract_account_hash.as_bytes(),
            H256::zero().as_bytes(),
            state.snark_wrapper_vk_hash.as_bytes(),
        )
        .await?;
    tx.via_protocol_versions_dal().mark_upgrade_as_executed(H256::zero(), 0).await?;
    tx.via_indexer_dal().init_from_bootstrap(MODULE, &state, position).await?;
    tx.via_l1_block_dal().save_l1_blocks(&[position.block]).await?;
    bootstrap.client.confirm_checkpoint(position).await?;
    tx.commit().await?;
    Ok(state.wallets)
}
