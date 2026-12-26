use anyhow::{ensure, Context};
use via_btc_client::client::{CheckpointStatus, ForkError, ROLLBACK_SEARCH_LIMIT};
use via_indexer_dal::{
    via_indexer_dal::{IncompleteHistory, Repair, ViaIndexerDal},
    Connection, Indexer, IndexerDal,
};
use zksync_types::btc_block::{ReplacedBlock, ScanCheckpoint};

use crate::{metrics::METRICS, L1Indexer, ReplayPending, L1_BLOCKS_CHUNK};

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

        let conflict = if repair.rebuild {
            dal.restore_conflict(&repair).await?.map(|reason| {
                format!(
                    "History rebuild conflict ({reason}). Saved block {}, replay target {}",
                    repair.original.block.height, repair.target
                )
            })
        } else {
            // A wallet decision can move the replay start below the search limit.
            // A second fork above that start must still share the block at the limit.
            let boundary = repair.original.through().height.saturating_sub(ROLLBACK_SEARCH_LIMIT);
            let crossed = repair.replay_from.is_some_and(|first| first <= boundary)
                && !dal.shares_replay_block(boundary).await?;
            crossed.then(|| {
                "Bitcoin fork exceeds the history repair limit or lacks a shared block there"
                    .to_owned()
            })
        };
        if let Some(reason) = conflict {
            dal.dispute(repair.id, &reason).await?;
            transaction.commit().await?;
            anyhow::bail!("{reason}. Preserve both copies and reconcile.");
        }
        dal.publish_replay(&repair, saved).await?;
        self.indexer.client().confirm_checkpoint(saved).await?;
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
        dal.check_original(repair).await?;
        if repair.replay_from.is_some() {
            dal.check_replay(repair, staged).await?;
        }
        let previous = if repair.rebuild {
            dal.use_rebuild().await?;
            staged
        } else {
            repair.original
        };
        let anchor = match self.replay_anchor(&mut dal, previous).await {
            Err(error) if error.is::<IncompleteHistory>() => {
                dal.dispute(repair.id, &error.to_string()).await?;
                transaction.commit().await?;
                return Err(error);
            }
            result => result?,
        };
        if repair.rebuild {
            dal.rewind_rebuild(Self::module_name(), anchor).await?;
        } else {
            dal.seed_fork(Self::module_name(), repair, anchor).await?;
        }
        transaction.commit().await?;
        tracing::info!(repair = repair.id, ?anchor, "Prepared history replay");
        Ok(())
    }

    async fn replay_anchor(
        &self,
        dal: &mut ViaIndexerDal<'_, '_>,
        original: ScanCheckpoint,
    ) -> anyhow::Result<ScanCheckpoint> {
        dal.check_position(original).await?;
        let last = original.through();
        let stored = dal.stored_path(last, ROLLBACK_SEARCH_LIMIT).await?;
        let fork = match self.indexer.client().fork_point(last, &stored).await {
            Ok(block) => block,
            Err(ForkError::Source(error)) => {
                return Err(error.context("Checking active Bitcoin ancestry"))
            }
            Err(ForkError::MissingHistory) => {
                anyhow::bail!(IncompleteHistory("Incomplete stored Bitcoin ancestry"))
            }
            Err(ForkError::BeyondLimit) => {
                anyhow::bail!(IncompleteHistory("Bitcoin fork exceeds the history repair limit"))
            }
        };
        ensure!(
            fork != last,
            "Saved Bitcoin branch returned after replacement. Preserve history and reconcile."
        );
        let anchor = dal.replay_anchor(fork).await?;
        let active = self
            .indexer
            .client()
            .check_checkpoint(anchor)
            .await
            .context("Checking the retained Bitcoin history")?;
        ensure!(matches!(active, CheckpointStatus::Active(_)), "History replay anchor changed");
        Ok(anchor)
    }
}
