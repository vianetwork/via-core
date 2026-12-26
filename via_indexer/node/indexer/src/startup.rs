use anyhow::{ensure, Context};
use via_btc_client::{bootstrap::ViaBootstrap, client::CheckpointStatus};
use via_indexer_dal::{
    via_indexer_dal::{
        History, IncompleteHistory, PaymentCounts, Repair, ViaIndexerDal, HISTORY_OWNER,
    },
    Connection, ConnectionPool, Indexer, IndexerDal,
};
use zksync_types::{
    btc_block::ScanCheckpoint,
    via_wallet::{SystemWallets, SystemWalletsDetails},
};

use crate::MODULE;

enum Seed<'a> {
    Fresh,
    Reset,
    Rebuild(&'a Repair),
}

/// A pending repair can start only the history task. Its first poll resumes the separate copy.
pub(super) async fn indexer_wallets(
    pool: &ConnectionPool<Indexer>,
    bootstrap: &ViaBootstrap,
    restart_indexing: bool,
) -> anyhow::Result<SystemWallets> {
    let mut storage = pool.connection().await?;
    let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
    let mut dal = transaction.via_indexer_dal();
    if restart_indexing {
        let wallets = bootstrap_history(bootstrap, &mut dal, Seed::Reset).await?;
        transaction.commit().await?;
        return Ok(wallets);
    }

    let wallets = match dal.history(MODULE).await? {
        None => {
            dal.rebuild_target(None).await?;
            bootstrap_history(bootstrap, &mut dal, Seed::Fresh).await?
        }
        Some(History::Ready(saved)) => {
            if let Some(wallets) = open_saved(bootstrap, transaction, saved).await? {
                return Ok(wallets);
            }
            transaction = HISTORY_OWNER.begin(&mut storage).await?;
            dal = transaction.via_indexer_dal();
            let Some(History::Repair(repair)) = dal.history(MODULE).await? else {
                anyhow::bail!("History changed before starting repair");
            };
            resume(bootstrap, &mut dal, repair).await?
        }
        Some(History::Repair(repair)) => resume(bootstrap, &mut dal, repair).await?,
    };
    transaction.commit().await?;
    Ok(wallets)
}

/// Return wallets for ordinary scanning or commit a stop before opening the repair.
async fn open_saved(
    bootstrap: &ViaBootstrap,
    mut transaction: Connection<'_, Indexer>,
    saved: ScanCheckpoint,
) -> anyhow::Result<Option<SystemWallets>> {
    let status = bootstrap.client.check_checkpoint(saved).await;
    // A confirmed replacement must survive even if the wallets cannot be read.
    if let Ok(CheckpointStatus::Replaced(block)) = status {
        tracing::warn!(?block, "Bitcoin block replaced. Scheduling repair");
        ViaIndexerDal::commit_displacement(transaction, MODULE, block).await?;
        return Ok(None);
    }

    let mut dal = transaction.via_indexer_dal();
    let audit = async {
        let target = dal.rebuild_target(Some(saved)).await?;
        if target.is_none() {
            status?;
            // The bootstrap can move after the saved tip was checked.
            check_bootstrap(bootstrap, &mut dal, None).await?;
        }
        anyhow::Ok(target)
    };
    let wallets = match audit.await {
        Ok(None) => Some(dal.wallets_at(saved.block.height).await?),
        Ok(target) => {
            dal.pause_history(MODULE, target).await?;
            None
        }
        Err(error) if error.is::<IncompleteHistory>() => {
            let stop = async {
                let mut dal = transaction.via_indexer_dal();
                let id = dal.pause_history(MODULE, None).await?;
                dal.dispute(id, &error.to_string()).await?;
                transaction.commit().await?;
                anyhow::Ok(())
            };
            stop.await
                .with_context(|| format!("Bitcoin history stop unconfirmed after {error:#}"))?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    transaction.commit().await?;
    Ok(wallets)
}

async fn check_bootstrap(
    bootstrap: &ViaBootstrap,
    dal: &mut ViaIndexerDal<'_, '_>,
    replay_from: Option<u32>,
) -> anyhow::Result<()> {
    // Bitcoin looks up the configured txid, but wallet rows use the normalized ID without input scripts.
    let (state, start) = bootstrap.process_bootstrap_messages().await?;
    if let Some(first) = replay_from {
        ensure!(first == state.starting_block_number, "History rebuild bootstrap height changed");
    }
    // A different configured transaction alone is not evidence that the stored branch changed.
    dal.check_bootstrap(&state.bootstrap_tx_id.to_string()).await?;
    dal.check_position(start).await?;
    ensure!(
        dal.wallets_at(state.starting_block_number).await? == state.wallets,
        "History bootstrap wallets changed"
    );
    Ok(())
}

async fn resume(
    bootstrap: &ViaBootstrap,
    dal: &mut ViaIndexerDal<'_, '_>,
    repair: Repair,
) -> anyhow::Result<SystemWallets> {
    if !repair.rebuild {
        dal.check_original(&repair).await?;
        check_bootstrap(bootstrap, dal, None).await?;
    }
    if let Some(first) = repair.replay_from {
        let position = dal.replay_position(&repair).await?;
        dal.check_replay(&repair, position).await?;
        dal.use_rebuild().await?;
        if repair.rebuild {
            check_bootstrap(bootstrap, dal, Some(first)).await?;
        }
        return dal.wallets_at(position.block.height).await;
    }
    if repair.rebuild {
        return bootstrap_history(bootstrap, dal, Seed::Rebuild(&repair)).await;
    }
    ensure!(
        matches!(bootstrap.client.check_checkpoint(repair.original).await?, CheckpointStatus::Replaced(_)),
        "Bitcoin history stopped after a replaced block. The original branch returned. Preserve history and reconcile."
    );
    dal.wallets_at(repair.original.block.height).await
}

async fn bootstrap_history(
    bootstrap: &ViaBootstrap,
    dal: &mut ViaIndexerDal<'_, '_>,
    seed: Seed<'_>,
) -> anyhow::Result<SystemWallets> {
    let (state, checkpoint) = bootstrap.process_bootstrap_messages().await?;
    let start = state.starting_block_number;
    let CheckpointStatus::Active(active) = bootstrap.client.check_checkpoint(checkpoint).await?
    else {
        anyhow::bail!("Bitcoin bootstrap changed before history initialization");
    };
    let path = active.opening_path()?;
    let (parent, blocks) = path.split_first().context("Missing bootstrap ancestry")?;
    if let Seed::Rebuild(repair) = seed {
        ensure!(start == checkpoint.block.height, "Bootstrap height mismatch");
        dal.seed_replay(repair, checkpoint).await?;
        dal.use_rebuild().await?;
        dal.insert_wallets(&SystemWalletsDetails::try_from(&state)?, start.into()).await?;
    } else {
        if let Seed::Reset = seed {
            tracing::warn!(
                start,
                "Explicit history reset requested. Replacing indexed payments and wallets"
            );
            dal.reset_history().await?;
        }
        dal.init_from_bootstrap(MODULE, &state, checkpoint).await?;
    }
    dal.record_path(
        ScanCheckpoint::at(parent.height, parent.hash),
        checkpoint,
        blocks,
        &[PaymentCounts::default()],
    )
    .await?;
    bootstrap.client.confirm_checkpoint(checkpoint).await?;
    tracing::info!("Indexer replays the blocks after bootstrap block {start}");
    Ok(state.wallets)
}
