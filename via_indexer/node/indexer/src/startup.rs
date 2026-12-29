use anyhow::{ensure, Context};
use via_btc_client::{bootstrap::ViaBootstrap, client::CheckpointStatus};
use via_indexer_dal::{
    via_indexer_dal::{PaymentCounts, HISTORY_OWNER},
    Connection, ConnectionPool, Indexer, IndexerDal,
};
use zksync_types::btc_block::ScanCheckpoint;

use crate::MODULE;

/// Refuse to resume a store that differs from its own ledger or from the configured bootstrap.
/// A replaced Bitcoin block is not an error here. The first poll rewinds to the shared branch.
pub(super) async fn initialize(
    pool: &ConnectionPool<Indexer>,
    bootstrap: &ViaBootstrap,
    restart_indexing: bool,
) -> anyhow::Result<()> {
    let mut storage = pool.connection().await?;
    let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
    let mut dal = transaction.via_indexer_dal();
    if restart_indexing {
        tracing::warn!("Explicit history reset requested. Replacing indexed payments and wallets");
        dal.reset_history().await?;
        return seed(bootstrap, transaction).await;
    }
    let saved = dal.read_checkpoint(MODULE).await?;
    dal.check_history(saved).await?;
    if saved.is_none() {
        return seed(bootstrap, transaction).await;
    }

    // The ledger already links the start height to the block that mined the bootstrap.
    let state = bootstrap.mined_state().await?;
    let height = state.starting_block_number;
    // Wallet rows use the normalized ID without input scripts.
    dal.check_bootstrap(&state.bootstrap_tx_id.to_string(), height).await?;
    ensure!(dal.wallets_at(height).await? == state.wallets, "History bootstrap wallets changed");
    transaction.commit().await.map_err(Into::into)
}

async fn seed(
    bootstrap: &ViaBootstrap,
    mut transaction: Connection<'_, Indexer>,
) -> anyhow::Result<()> {
    let mut dal = transaction.via_indexer_dal();
    let (state, checkpoint) = bootstrap.process_bootstrap_messages().await?;
    let path = match bootstrap.client.check_history_checkpoint(checkpoint).await? {
        CheckpointStatus::Active(active) => active.opening_path()?,
        CheckpointStatus::Replaced(_) => {
            anyhow::bail!("Bitcoin bootstrap changed before history initialization")
        }
    };
    let (parent, blocks) = path.split_first().context("Missing bootstrap ancestry")?;
    dal.init_from_bootstrap(MODULE, &state, checkpoint).await?;
    let opening = ScanCheckpoint::at(parent.height, parent.hash);
    dal.record_path(opening, checkpoint, blocks, &[PaymentCounts::default()]).await?;
    bootstrap.client.confirm_checkpoint(checkpoint).await?;
    transaction.commit().await?;
    tracing::info!("Indexer replays the blocks after {}", state.starting_block_number);
    Ok(())
}
