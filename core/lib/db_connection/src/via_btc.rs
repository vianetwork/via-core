mod headers;
mod sender;

use std::{future::Future, time::Duration};

// Callers await the first save without listening for shutdown, and come here only if it fails.
// Every save here is a retry, so shutdown can drop it while it waits for a connection or lock.
// `false` means unconfirmed, because PostgreSQL may still apply a commit that was already sent.
pub async fn retry_marker<F: Future<Output = anyhow::Result<()>>>(
    period: Duration,
    stop: impl Future,
    mut save: impl FnMut() -> F,
) -> bool {
    let saving = async {
        while let Err(cause) = save().await {
            tracing::error!("Failed to persist the Bitcoin recovery marker: {cause:#}");
            tokio::time::sleep(period).await;
        }
    };
    tokio::select! {
        biased;
        _ = saving => true,
        _ = stop => false,
    }
}

// The sender owns the batch directly. The verifier reaches it through the vote request.
#[macro_export]
macro_rules! bitcoin_inscription_queries {
    ($batch:literal, $join:literal) => {
        /// One pending attempt per request. A replaced or confirmed attempt cannot keep a batch overdue.
        pub async fn pending_inscriptions(&mut self, cutoff: i64) -> $crate::error::DalResult<(i64, Option<i64>, i64)> {
            use $crate::instrument::InstrumentExt;

            let row = sqlx::query!(
                r#"
            WITH pending AS (
                SELECT DISTINCT ON (r.id) "# + $batch + r#" AS batch, h.sent_at_block
                FROM via_btc_inscriptions_request r
                LEFT JOIN via_btc_inscriptions_request_history h ON h.inscription_request_id = r.id"# + $join + r#"
                WHERE r.confirmed_inscriptions_request_history_id IS NULL
                ORDER BY r.id, h.id DESC
            )
            SELECT COUNT(sent_at_block) AS "count!",
                   COUNT(*) FILTER (WHERE sent_at_block IS NULL) AS "queued!",
                   CASE WHEN COUNT(*) FILTER (WHERE sent_at_block <= $1) = 0 THEN 0
                        ELSE MIN(batch) FILTER (WHERE sent_at_block <= $1)
                   END AS "first_batch?"
            FROM pending
            "#,
                cutoff,
            )
            .instrument("pending_inscriptions")
            .fetch_one(self.storage)
            .await?;
            Ok((row.count, row.first_batch, row.queued))
        }
    };
}

/// Each database compiles these queries against its own SQLx schema and connection marker.
/// The history reader owns its stop flag. The other readers use their existing reorg marker.
#[macro_export]
macro_rules! bitcoin_checkpoint_queries {
    (watch, $db:ident, $stop:ident $(, $payments:ident)?) => {
        $crate::bitcoin_checkpoint_queries!("via_indexer_metadata", "FALSE");

        pub async fn get_or_seed_detector_tip(
            &mut self,
            saved: Option<zksync_types::btc_block::ScanCheckpoint>,
        ) -> $crate::error::DalResult<Option<i64>> {
            if let Some((height, _)) = self.storage.via_l1_block_dal().get_last_l1_block().await? {
                return Ok(Some(height));
            }
            // Looking up this height again could hide a replacement of the block the reader saved.
            let Some(saved) = saved else { return Ok(None) };
            let height = i64::from(saved.block.height);
            self.storage.via_l1_block_dal().insert_l1_block(height, saved.block.hash.to_string()).await?;
            Ok(Some(height))
        }

        pub async fn watch_blocked(&mut self) -> $crate::error::DalResult<bool> {
            if self.storage.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
                return Ok(true);
            }
            // A shorter Bitcoin tip can reach the proof position while payment evidence is ahead.
            $(
                if self.read_checkpoint($payments).await?.is_some() {
                    return Ok(true);
                }
            )?
            Ok(false)
        }

        pub async fn ready_watch_checkpoint(
            &mut self,
        ) -> $crate::error::DalResult<Option<zksync_types::btc_block::ScanCheckpoint>> {
            if self.watch_blocked().await? {
                return Ok(None);
            }
            self.watch_checkpoint().await.map(Some)
        }

        // A sender or verifier can see a replacement before the next scan.
        // Persist only confirmed displacement, under the same locks as the reader.
        pub async fn retain_displacement<T>(&mut self, result: anyhow::Result<T>) -> anyhow::Result<T> {
            use anyhow::Context as _;
            use zksync_types::btc_block::ReplacedBlock;

            if let Some(ReplacedBlock(block)) = result.as_ref().err().and_then(|err| err.downcast_ref()) {
                self.persist_displacement(*block).await.context(ReplacedBlock(*block))?;
            }
            result
        }

        // The owner has already rolled back any staged work.
        // Preserve the observation even when PostgreSQL rejects the write or its commit.
        pub async fn commit_displacement(
            mut owner: $crate::connection::Connection<'_, $db>,
            block: zksync_types::btc_block::BitcoinBlock,
        ) -> anyhow::Result<()> {
            use anyhow::Context as _;
            use zksync_types::btc_block::ReplacedBlock;

            owner.via_indexer_dal().$stop(block).await.context(ReplacedBlock(block))?;
            owner.commit().await.context(ReplacedBlock(block))
        }

        pub async fn resume_watch(
            mut owner: $crate::connection::Connection<'_, $db>,
            checked: anyhow::Result<zksync_types::btc_block::ScanCheckpoint>,
        ) -> anyhow::Result<zksync_types::via_wallet::SystemWallets> {
            use zksync_types::btc_block::ReplacedBlock;

            let height = match checked {
                Ok(saved) => saved.block.height,
                Err(error) => {
                    if let Some(&ReplacedBlock(block)) = error.downcast_ref() {
                        Self::commit_displacement(owner, block).await?;
                    }
                    return Err(error);
                }
            };
            owner.via_indexer_dal().ensure_watch_coverage(Some(height)).await?;
            let wallets = owner.via_indexer_dal().wallets_at(height).await?;
            owner.commit().await?;
            Ok(wallets)
        }

        // A failed initialization releases its connection before any retry, even for a singleton pool.
        pub async fn confirm_startup_stop(
            pool: &$crate::connection_pool::ConnectionPool<$db>,
            period: std::time::Duration,
            result: anyhow::Result<zksync_types::via_wallet::SystemWallets>,
        ) -> anyhow::Result<zksync_types::via_wallet::SystemWallets> {
            use zksync_types::btc_block::ReplacedBlock;

            let Err(error) = result else { return result };
            let unsaved = error.downcast_ref().filter(|_| error.is::<$crate::error::DalError>());
            let Some(&ReplacedBlock(block)) = unsaved else { return Err(error) };
            Self::retry_displacement(pool, error, period, std::future::pending::<()>()).await?;
            Err(block.replaced())
        }

        // ReplacedBlock alone means persistence succeeded.
        // Nested DAL errors indicate failed writes or commits.
        // Rechecking Bitcoin risks missing displacement after branch restoration.
        pub async fn retry_displacement(
            pool: &$crate::connection_pool::ConnectionPool<$db>,
            error: anyhow::Error,
            period: std::time::Duration,
            stop: impl std::future::Future,
        ) -> anyhow::Result<()> {
            use zksync_types::btc_block::ReplacedBlock;

            let unsaved = error.downcast_ref().filter(|_| error.is::<$crate::error::DalError>());
            let Some(&ReplacedBlock(block)) = unsaved else { return Ok(()) };
            let save = || async {
                let mut storage = pool.connection_tagged("via_btc_recovery").await?;
                storage.via_indexer_dal().persist_displacement(block).await
            };
            if $crate::via_btc::retry_marker(period, stop, save).await {
                Ok(())
            } else {
                Err(error.context("Bitcoin recovery marker unconfirmed. Reconcile before restart."))
            }
        }

        async fn persist_displacement(
            &mut self,
            block: zksync_types::btc_block::BitcoinBlock,
        ) -> anyhow::Result<()> {
            let mut tx = BTC_WATCH_OWNER.begin(self.storage).await?;
            let pending = tx.via_l1_block_dal().has_reorg_in_progress().await?;
            if !matches!(pending, Some((height, _)) if height <= i64::from(block.height)) {
                tx.via_indexer_dal().$stop(block).await?;
            }
            tx.commit().await?;
            Ok(())
        }

        pub async fn inscription_source(
            &mut self,
        ) -> anyhow::Result<(zksync_types::btc_block::ScanCheckpoint, zksync_types::via_wallet::SystemWallets)> {
            let saved = self.ready_watch_checkpoint().await?
                .ok_or_else(|| anyhow::anyhow!("Bitcoin recovery blocks new inscriptions"))?;
            Ok((saved, self.wallets_at(saved.block.height).await?))
        }

        pub async fn admit_inscription(
            &mut self,
            saved: zksync_types::btc_block::ScanCheckpoint,
            wallets: &zksync_types::via_wallet::SystemWallets,
            watch_confirmations: u64,
            verified_tip: impl std::future::Future<Output = anyhow::Result<u64>>,
        ) -> anyhow::Result<($crate::connection::Connection<'_, $db>, i64)> {
            use zksync_types::btc_block::ReplacedBlock;

            // Releasing a savepoint would let an outer rollback erase a published pair.
            anyhow::ensure!(!self.storage.in_transaction(), "Sending requires the outermost transaction");
            let mut tx = BTC_WATCH_OWNER.begin(self.storage).await?;
            let mut dal = tx.via_indexer_dal();
            let current = dal.ready_watch_checkpoint().await? == Some(saved)
                && dal.wallets_at(saved.block.height).await? == *wallets;
            anyhow::ensure!(current, "Bitcoin recovery state, checkpoint or wallet changed before broadcast");
            // Poll only after acquiring reader ownership.
            // Bitcoin may change while waiting.
            let tip = match verified_tip.await {
                Ok(tip) => tip,
                Err(error) => {
                    if let Some(&ReplacedBlock(block)) = error.downcast_ref() {
                        Self::commit_displacement(tx, block).await?;
                    }
                    return Err(error);
                }
            };
            anyhow::ensure!(
                saved.is_caught_up(tip, watch_confirmations),
                "Bitcoin reader at {} is not caught up to tip {tip} with {watch_confirmations} confirmations",
                saved.block.height
            );
            // The caller records the exact signed pair under this lock before publication.
            Ok((tx, i64::try_from(tip)?))
        }

        // A deeper fork can displace the checkpoint while a marker for unread headers is pending.
        // Batch zero has a single row. Keep the earliest affected height so recovery cannot clear the stop.
        pub async fn record_displaced_checkpoint(
            &mut self,
            block: zksync_types::btc_block::BitcoinBlock,
        ) -> $crate::error::DalResult<()> {
            use $crate::instrument::InstrumentExt;

            sqlx::query!(
                r#"INSERT INTO via_l1_reorg (l1_block_number, l1_batch_number) VALUES ($1, 0)
                   ON CONFLICT (l1_batch_number) DO UPDATE SET l1_block_number = EXCLUDED.l1_block_number
                   WHERE via_l1_reorg.l1_block_number > EXCLUDED.l1_block_number"#,
                i64::from(block.height),
            )
            .instrument("record_displaced_checkpoint")
            .report_latency()
            .execute(&mut *self.storage)
            .await?;
            Ok(())
        }

        pub async fn advance_watch(
            &mut self,
            checkpoint: zksync_types::btc_block::ScanCheckpoint,
            verified: &[zksync_types::btc_block::BitcoinBlock],
            rows: Vec<(i64, String)>,
            wallets: &zksync_types::via_wallet::SystemWalletsDetails,
        ) -> anyhow::Result<()> {
            self.store_watch_headers(checkpoint, verified, rows).await?;
            self.advance_checkpoint("via_btc_watch", checkpoint, wallets).await?;
            Ok(())
        }

        pub async fn store_watch_headers(
            &mut self,
            checkpoint: zksync_types::btc_block::ScanCheckpoint,
            verified: &[zksync_types::btc_block::BitcoinBlock],
            mut rows: Vec<(i64, String)>,
        ) -> anyhow::Result<()> {
            // Sparse first pages require reading only uncovered proposal heights.
            let through = rows.last().map_or(0, |row| row.0);
            let extra = &verified[verified.partition_point(|b| i64::from(b.height) <= through)..];
            if let Some(first) = extra.first() {
                rows.extend(
                    self.storage
                        .via_l1_block_dal()
                        .list_l1_blocks(first.height.into(), extra.len().try_into()?)
                        .await?,
                );
            }
            // The detector only appends. Fill gaps from verified bodies under the same lock as its writes.
            // A proposal above the scan can prove ancestry but cannot supply a missing body.
            let mut rows = rows.into_iter().peekable();
            for block in verified {
                let height = i64::from(block.height);
                if let Some((_, hash)) = rows.next_if(|row| row.0 == height) {
                    block.check_detector(&hash)?;
                } else if block.height <= checkpoint.block.height {
                    self.storage.via_l1_block_dal().insert_l1_block(height, block.hash.to_string()).await?;
                }
            }
            anyhow::ensure!(verified.contains(&checkpoint.block), "Missing verified Bitcoin scan endpoint");
            Ok(())
        }

        pub async fn watch_wallets(&mut self) -> anyhow::Result<zksync_types::via_wallet::SystemWallets> {
            let saved = self.watch_checkpoint().await?;
            self.wallets_at(saved.block.height).await
        }

        pub async fn watch_checkpoint(
            &mut self,
        ) -> $crate::error::DalResult<zksync_types::btc_block::ScanCheckpoint> {
            self.read_checkpoint("via_btc_watch").await?.ok_or_else(|| {
                $crate::instrument::Instrumented::new("watch_checkpoint")
                    .constraint_error(anyhow::anyhow!("Bitcoin watch has no checkpoint. Preserve state and reconcile."))
            })
        }
    };
    ($table:literal, $stopped:literal) => {
        pub async fn read_checkpoint(
            &mut self,
            module: &str,
        ) -> $crate::error::DalResult<Option<zksync_types::btc_block::ScanCheckpoint>> {
            let Some((checkpoint, stopped)) = self.checkpoint_state(module).await? else {
                return Ok(None);
            };
            if stopped {
                return Err($crate::instrument::Instrumented::new("read_checkpoint").constraint_error(
                    anyhow::anyhow!("Bitcoin history stopped after a replaced block. Preserve history and reconcile.")
                ));
            }
            Ok(Some(checkpoint))
        }

        async fn checkpoint_state(
            &mut self,
            module: &str,
        ) -> $crate::error::DalResult<Option<(zksync_types::btc_block::ScanCheckpoint, bool)>> {
            use $crate::instrument::{InstrumentExt, Instrumented};

            let row = sqlx::query!(
                "SELECT last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, "
                    + $stopped + " AS \"stopped!\" FROM " + $table + " WHERE module = $1",
                module,
            )
            .instrument("read_checkpoint")
            .report_latency()
            .fetch_optional(&mut *self.storage)
            .await?;
            let Some(row) = row else { return Ok(None) };
            let query = Instrumented::new("read_checkpoint");
            zksync_types::btc_block::ScanCheckpoint::from_storage(
                row.last_indexer_l1_block,
                row.last_indexer_l1_hash,
                row.required_l1_block,
                row.required_l1_hash,
            )
            .map(|checkpoint| Some((checkpoint, row.stopped)))
            .map_err(|error| query.constraint_error(error))
        }

        pub async fn init_from_bootstrap(
            &mut self,
            module: &str,
            state: &zksync_types::via_bootstrap::BootstrapState,
            checkpoint: zksync_types::btc_block::ScanCheckpoint,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(self.storage.in_transaction(), "Bootstrap requires a transaction");
            anyhow::ensure!(state.starting_block_number == checkpoint.block.height, "Bootstrap height mismatch");
            let wallets = zksync_types::via_wallet::SystemWalletsDetails::try_from(state)?;
            self.insert_wallets(&wallets, state.starting_block_number.into()).await?;
            self.init_checkpoint(module, checkpoint).await?;
            Ok(())
        }

        pub async fn init_checkpoint(
            &mut self,
            module: &str,
            checkpoint: zksync_types::btc_block::ScanCheckpoint,
        ) -> $crate::error::DalResult<()> {
            use $crate::instrument::InstrumentExt;

            let (height, hash, required_height, required_hash) = checkpoint.into_storage();
            sqlx::query!(
                "INSERT INTO " + $table +
                " (module, last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, updated_at)
                 VALUES ($1, $2, $3, $4, $5, NOW())",
                module,
                height,
                hash,
                required_height,
                required_hash,
            )
            .instrument("init_checkpoint")
            .report_latency()
            .execute(&mut *self.storage)
            .await?;
            Ok(())
        }

        pub async fn advance_checkpoint(
            &mut self,
            module: &str,
            checkpoint: zksync_types::btc_block::ScanCheckpoint,
            wallets: &zksync_types::via_wallet::SystemWalletsDetails,
        ) -> $crate::error::DalResult<()> {
            use $crate::instrument::{InstrumentExt, Instrumented};

            if !wallets.0.is_empty() {
                if !self.storage.in_transaction() {
                    return Err(Instrumented::new("advance_checkpoint").constraint_error(
                        anyhow::anyhow!("Wallet changes require the scan transaction")
                    ));
                }
                self.insert_wallets(wallets, checkpoint.block.height.into()).await?;
            }
            let (height, hash, required_height, required_hash) = checkpoint.into_storage();
            let result = sqlx::query!(
                "UPDATE " + $table +
                " SET last_indexer_l1_block = $2, last_indexer_l1_hash = $3,
                      required_l1_block = $4, required_l1_hash = $5, updated_at = NOW()
                  WHERE module = $1 AND NOT " + $stopped,
                module,
                height,
                hash,
                required_height,
                required_hash,
            )
            .instrument("advance_checkpoint")
            .report_latency()
            .execute(&mut *self.storage)
            .await?;
            if result.rows_affected() != 1 {
                return Err(Instrumented::new("advance_checkpoint")
                    .constraint_error(anyhow::anyhow!("Missing or stopped Bitcoin checkpoint for {module}")));
            }
            Ok(())
        }

        // Each store must recover the same wallet for a given Bitcoin height.
        // Adapted from Via's wallet queries (reject empty lists and order each role by height, then row ID).
        // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/lib/dal/src/via_wallet_dal.rs#L12-L90
        pub async fn insert_wallets(
            &mut self,
            wallets: &zksync_types::via_wallet::SystemWalletsDetails,
            height: i64,
        ) -> $crate::error::DalResult<()> {
            use $crate::instrument::{InstrumentExt, Instrumented};

            let mut tx = self.storage.start_transaction().await?;
            for (role, wallet) in &wallets.0 {
                if wallet.addresses.is_empty() {
                    return Err(Instrumented::new("insert_wallet").arg_error(
                        "addresses",
                        anyhow::anyhow!("No addresses for {role} at Bitcoin block {height}"),
                    ));
                }
                let addresses = wallet.addresses.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
                sqlx::query!(
                    r#"
                INSERT INTO
                via_wallets (role, address, tx_hash, l1_block_number)
                VALUES
                ($1, $2, $3, $4)
                ON CONFLICT (tx_hash, address, role) DO NOTHING
                "#,
                    role.to_string(),
                    addresses,
                    wallet.txid.to_string(),
                    height,
                )
                .instrument("insert_wallet")
                .report_latency()
                .execute(&mut tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        }

        pub async fn wallets_at(&mut self, height: u32) -> anyhow::Result<zksync_types::via_wallet::SystemWallets> {
            let rows = self.get_system_wallets_raw(height.into()).await?
                .ok_or_else(|| anyhow::anyhow!("System wallets are missing at Bitcoin checkpoint {height}"))?;
            zksync_types::via_wallet::SystemWallets::try_from(rows)
        }

        // All writes in a scan share a timestamp. Order by Bitcoin height and then insertion order.
        pub async fn get_system_wallets_raw(
            &mut self,
            height: i64,
        ) -> $crate::error::DalResult<Option<std::collections::HashMap<String, String>>> {
            use $crate::instrument::InstrumentExt;
            let rows = sqlx::query!(
                r#"
            SELECT DISTINCT
            ON (ROLE)
                ROLE,
                ADDRESS
            FROM
                VIA_WALLETS
            WHERE
                L1_BLOCK_NUMBER <= $1
            ORDER BY
                ROLE,
                L1_BLOCK_NUMBER DESC,
                ID DESC
            "#,
                height,
            )
            .instrument("get_system_wallets_raw")
            .report_latency()
            .fetch_all(&mut *self.storage)
            .await?;

            Ok((!rows.is_empty()).then(|| rows.into_iter().map(|row| (row.role, row.address)).collect()))
        }
    };
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    #[tokio::test]
    async fn shutdown_drops_a_waiting_retry_but_keeps_a_finished_save() {
        let mut attempts = 0;
        let waiting = retry_marker(Duration::ZERO, ready(()), || {
            attempts += 1;
            pending()
        });
        let interrupted = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert_eq!(interrupted, Ok(false));
        assert_eq!(attempts, 1);

        // Without `biased`, a saved marker would be reported as lost about half the time.
        for _ in 0..32 {
            let finished = retry_marker(Duration::ZERO, ready(()), || ready(Ok(())));
            assert!(finished.await);
        }
    }
}
