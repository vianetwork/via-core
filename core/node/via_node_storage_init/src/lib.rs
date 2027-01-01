use std::sync::Arc;

use anyhow::{ensure, Context};
use via_btc_client::{
    bootstrap::ViaBootstrap,
    client::{BitcoinClient, HEAD_MAX_AGE},
    traits::BitcoinOps,
};
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};
use zksync_dal::{
    via_indexer_dal::{ViaIndexerDal, BTC_WATCH_OWNER},
    ConnectionPool, Core, CoreDal,
};
use zksync_types::via_wallet::SystemWallets;

const MODULE: &str = "via_btc_watch";

/// Only genesis and a new external node supply a bootstrap. Normal main-node startup must resume.
pub async fn initialize_storage(
    pool: ConnectionPool<Core>,
    client: Arc<BitcoinClient>,
    genesis: Option<ViaGenesisConfig>,
    config: ViaBtcWatchConfig,
) -> anyhow::Result<SystemWallets> {
    let period = config.poll_interval();
    let result = resume_or_bootstrap(&pool, client, genesis, config).await;
    ViaIndexerDal::confirm_startup_stop(&pool, period, result).await
}

async fn resume_or_bootstrap(
    pool: &ConnectionPool<Core>,
    client: Arc<BitcoinClient>,
    genesis: Option<ViaGenesisConfig>,
    config: ViaBtcWatchConfig,
) -> anyhow::Result<SystemWallets> {
    let mut storage = pool.connection().await?;
    let mut tx = BTC_WATCH_OWNER.begin(&mut storage).await?;
    // The first answer also proves that Bitcoin serves the configured network.
    client.head(HEAD_MAX_AGE).await?;
    let saved = tx.via_indexer_dal().read_checkpoint(MODULE).await?;
    let pending = tx.via_l1_block_dal().has_reorg_in_progress().await?;
    if let Some(position) = saved {
        let checked =
            client.check_restart(position, &config, pending.map(|(height, _)| height)).await;
        return ViaIndexerDal::resume_watch(tx, checked).await;
    }

    let genesis =
        genesis.context("Missing Bitcoin watch checkpoint. Preserve the store and reconcile.")?;
    ensure!(
        pending.is_none() && tx.via_l1_block_dal().get_last_l1_block().await?.is_none(),
        "Bitcoin state exists without a checkpoint. Preserve the store and reconcile."
    );
    tx.via_indexer_dal().ensure_watch_coverage(None).await?;
    let (state, position) =
        ViaBootstrap::new(client.clone(), genesis).process_bootstrap_messages().await?;
    tx.via_indexer_dal().init_from_bootstrap(MODULE, &state, position).await?;
    tx.via_l1_block_dal().save_l1_blocks(&[position.block]).await?;
    client.confirm_checkpoint(position).await?;
    tx.commit().await?;
    Ok(state.wallets)
}
