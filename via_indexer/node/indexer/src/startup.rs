use anyhow::{ensure, Context};
use via_btc_client::{bootstrap::ViaBootstrap, client::CheckpointStatus};
use via_indexer_dal::{
    via_indexer_dal::{
        History, IncompleteHistory, PaymentCounts, Repair, ViaIndexerDal, HISTORY_OWNER,
    },
    Connection, ConnectionPool, Indexer, IndexerDal,
};
use zksync_types::{btc_block::ScanCheckpoint, via_wallet::SystemWalletsDetails};

use crate::{recovery::staged_checkpoint, MODULE};

enum Seed<'a> {
    Fresh,
    Reset,
    Rebuild(&'a Repair),
}

/// A pending repair can start only the history task. Its first poll resumes the separate copy.
pub(super) async fn initialize(
    pool: &ConnectionPool<Indexer>,
    bootstrap: &ViaBootstrap,
    restart_indexing: bool,
) -> anyhow::Result<()> {
    let mut storage = pool.connection().await?;
    let mut transaction = HISTORY_OWNER.begin(&mut storage).await?;
    let mut dal = transaction.via_indexer_dal();
    if restart_indexing {
        bootstrap_history(bootstrap, &mut dal, Seed::Reset).await?;
    } else if let Some(history) = dal.history(MODULE).await? {
        let repair = match history {
            History::Repair(repair) => repair,
            History::Ready(saved) => {
                match open_saved(bootstrap, transaction, saved).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(error) => {
                        drop(storage);
                        return Err(ViaIndexerDal::retry_displacement(
                            pool,
                            error,
                            std::time::Duration::from_secs(5),
                            std::future::pending::<()>(),
                        )
                        .await);
                    }
                }
                transaction = HISTORY_OWNER.begin(&mut storage).await?;
                dal = transaction.via_indexer_dal();
                let Some(History::Repair(repair)) = dal.history(MODULE).await? else {
                    anyhow::bail!("History changed before starting repair");
                };
                repair
            }
        };
        resume(bootstrap, &mut dal, repair).await?;
    } else {
        dal.rebuild_target(None).await?;
        bootstrap_history(bootstrap, &mut dal, Seed::Fresh).await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Return true if ready to scan, or commit the stop before opening a repair.
async fn open_saved(
    bootstrap: &ViaBootstrap,
    mut transaction: Connection<'_, Indexer>,
    saved: ScanCheckpoint,
) -> anyhow::Result<bool> {
    let status = bootstrap.client.check_history_checkpoint(saved).await;
    // A confirmed replacement must survive even if the wallets cannot be read.
    if let Ok(CheckpointStatus::Replaced(block)) = status {
        tracing::warn!(?block, "Bitcoin block replaced. Scheduling repair");
        ViaIndexerDal::commit_displacement(transaction, MODULE, saved, block)
            .await
            .inspect_err(|err| {
                tracing::error!("Retrying Bitcoin history stop before startup exits: {err:#}")
            })?;
        return Ok(false);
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
    let ready = match audit.await {
        Ok(None) => {
            dal.wallets_at(saved.block.height).await?;
            true
        }
        Ok(target) => {
            dal.pause_history(MODULE, target).await?;
            false
        }
        Err(error) => {
            let Some(reason) = error.downcast_ref::<IncompleteHistory>() else { return Err(error) };
            let stop = async {
                let mut dal = transaction.via_indexer_dal();
                let id = dal.pause_history(MODULE, None).await?;
                dal.dispute(id, reason.0).await?;
                transaction.commit().await?;
                anyhow::Ok(())
            };
            stop.await
                .with_context(|| format!("Bitcoin history stop unconfirmed after {error:#}"))?;
            return Err(error);
        }
    };
    transaction.commit().await?;
    Ok(ready)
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
) -> anyhow::Result<()> {
    if !repair.rebuild {
        dal.check_original(&repair).await?;
        check_bootstrap(bootstrap, dal, None).await?;
    }
    let saved = match staged_checkpoint(dal, &repair).await? {
        Some(saved) => {
            dal.check_replay(&repair, saved).await?;
            dal.use_rebuild().await?;
            if repair.rebuild {
                check_bootstrap(bootstrap, dal, repair.replay_from).await?;
            }
            saved
        }
        None if repair.rebuild => {
            return bootstrap_history(bootstrap, dal, Seed::Rebuild(&repair)).await
        }
        None => {
            let status = bootstrap.client.check_history_checkpoint(repair.original).await?;
            ensure!(
                matches!(status, CheckpointStatus::Replaced(_)),
                "Bitcoin history stopped after a replaced block. The original branch returned. \
                 Preserve history and reconcile."
            );
            repair.original
        }
    };
    dal.wallets_at(saved.block.height).await?;
    Ok(())
}

async fn bootstrap_history(
    bootstrap: &ViaBootstrap,
    dal: &mut ViaIndexerDal<'_, '_>,
    seed: Seed<'_>,
) -> anyhow::Result<()> {
    let (state, checkpoint) = bootstrap.process_bootstrap_messages().await?;
    let start = state.starting_block_number;
    let CheckpointStatus::Active(active) =
        bootstrap.client.check_history_checkpoint(checkpoint).await?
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
    Ok(())
}
