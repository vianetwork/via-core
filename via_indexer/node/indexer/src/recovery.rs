use anyhow::{ensure, Context};
use via_btc_client::client::{CheckpointStatus, ForkError, ROLLBACK_SEARCH_LIMIT};
use via_indexer_dal::{
    via_indexer_dal::{IncompleteHistory, Publication, Repair},
    Connection, Indexer, IndexerDal,
};
use zksync_types::btc_block::{ReplacedBlock, ScanCheckpoint};

use crate::{metrics::METRICS, L1Indexer, ReplayPending, L1_BLOCKS_CHUNK, MODULE};

impl L1Indexer {
    /// Each poll commits one bounded batch to the isolated copy or publishes the whole repair.
    pub(super) async fn repair(
        &mut self,
        mut transaction: Connection<'_, Indexer>,
        repair: Repair,
    ) -> anyhow::Result<()> {
        let mut dal = transaction.via_indexer_dal();
        if repair.replay_from.is_none() {
            ensure!(!repair.rebuild, "Waiting for history bootstrap before rebuilding");
            return self.prepare_fork(transaction, &repair, repair.original).await;
        }

        let saved = dal.replay_position(&repair).await?;
        let CheckpointStatus::Active(start) = self.indexer.client().check_checkpoint(saved).await?
        else {
            return self.prepare_fork(transaction, &repair, saved).await;
        };
        METRICS.current_block_number.set(start.tip as usize);
        if saved.block.height < repair.target {
            let end = start.end_height(0, L1_BLOCKS_CHUNK).min(repair.target);
            ensure!(end > saved.block.height, "Waiting for Bitcoin to reach the saved position");
            dal.use_rebuild().await?;
            let next =
                self.scan_into(&mut transaction, saved, start, end).await.map_err(|error| {
                    // The original stop is durable. Recheck the provisional branch on the next poll.
                    if error.is::<ReplacedBlock>() {
                        error.context(ReplayPending)
                    } else {
                        error
                    }
                })?;
            transaction.commit().await?;
            tracing::info!(
                repair = repair.id,
                height = next.block.height,
                "Replayed payment history"
            );
            return Ok(());
        }

        match dal.publish_replay(&repair, saved, ROLLBACK_SEARCH_LIMIT).await? {
            Publication::Disputed(reason) => {
                transaction.commit().await?;
                anyhow::bail!("{reason}. Preserve both copies and reconcile.");
            }
            Publication::Staged => self.indexer.client().confirm_checkpoint(saved).await?,
        }
        transaction.commit().await?;
        METRICS.last_indexed_block_number.set(saved.block.height as usize);
        tracing::info!(repair = repair.id, ?saved, "Published verified payment history");
        Ok(())
    }

    async fn prepare_fork(
        &self,
        mut transaction: Connection<'_, Indexer>,
        repair: &Repair,
        staged: ScanCheckpoint,
    ) -> anyhow::Result<()> {
        let mut dal = transaction.via_indexer_dal();
        let client = self.indexer.client();
        let last = if repair.rebuild {
            dal.use_rebuild().await?;
            staged.through()
        } else {
            repair.original.through()
        };
        let stored = dal.stored_path(last, ROLLBACK_SEARCH_LIMIT).await?;
        let walk = client.fork_point(last, &stored).await;
        // A returned branch leaves the reader stopped until another change.
        // Avoid hashing the entire history on each poll while there is nothing to replay.
        ensure!(
            !matches!(walk, Ok(fork) if fork == last),
            "Saved Bitcoin branch returned after replacement. Preserve history and reconcile."
        );
        dal.check_original(repair).await?;
        if repair.replay_from.is_some() {
            dal.check_replay(repair, staged).await?;
        }
        let fork = match walk {
            Ok(fork) => fork,
            Err(ForkError::Source(error)) => {
                return Err(error.context("Checking active Bitcoin ancestry"))
            }
            Err(gap) => {
                let reason = IncompleteHistory(if matches!(gap, ForkError::BeyondLimit) {
                    "Bitcoin fork exceeds the history repair limit"
                } else {
                    "Incomplete stored Bitcoin ancestry"
                });
                dal.dispute(repair.id, &reason.to_string()).await?;
                transaction.commit().await?;
                return Err(reason.into());
            }
        };
        let anchor = dal.replay_anchor(fork).await?;
        let active = client
            .check_checkpoint(anchor)
            .await
            .context("Checking the retained Bitcoin history")?;
        ensure!(matches!(active, CheckpointStatus::Active(_)), "History replay anchor changed");
        if repair.rebuild {
            dal.rewind_rebuild(MODULE, anchor).await?;
        } else {
            dal.seed_replay(repair, anchor).await?;
        }
        transaction.commit().await?;
        tracing::info!(repair = repair.id, ?anchor, "Prepared history replay");
        Ok(())
    }
}
