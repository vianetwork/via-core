use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use bitcoin::Address;
use vise::{Collector, Metrics};

use super::Inscriber;
use crate::traits::BitcoinOps;

#[derive(Debug)]
struct Request {
    iteration: u64,
    expires: Instant,
    change: u128,
}

/// One private worker owns the observation clients. A blocked read can outlive
/// the sender but cannot queue more reads or delay shutdown of its runtime.
#[derive(Debug)]
pub struct SenderObserver {
    iteration: Arc<AtomicU64>,
    requests: SyncSender<Request>,
}

impl SenderObserver {
    pub fn start<M, P, C, F>(
        collector: &'static Collector<Option<M>>,
        client: Arc<dyn BitcoinOps>,
        address: Address,
        delay: u32,
        connect: impl Fn() -> C + Send + 'static,
        measure: impl Fn(P, usize, i64) -> F + Send + 'static,
    ) -> anyhow::Result<Self>
    where
        M: Metrics + Clone,
        P: Clone,
        C: Future<Output = anyhow::Result<P>>,
        F: Future<Output = anyhow::Result<M>>,
    {
        let (requests, receiver) = sync_channel::<Request>(0);
        let iteration = Arc::new(AtomicU64::new(0));
        let current = Arc::downgrade(&iteration);
        let latest = Arc::new(Mutex::new(None::<(Request, M)>));
        let snapshot = latest.clone();
        collector.before_scrape(move || {
            let current = current.upgrade()?;
            let guard = snapshot.try_lock().ok()?;
            let (request, values) = guard.as_ref()?;
            (request.iteration == current.load(Ordering::Acquire)
                && Instant::now() < request.expires)
                .then(|| values.clone())
        })?;

        std::thread::Builder::new().name("via-inscriptions".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::warn!("Cannot start inscription observation runtime: {err}");
                    return;
                }
            };
            let pool = tokio::sync::OnceCell::new();
            for request in receiver {
                let result = runtime.block_on(async {
                    let balance = client.get_balance(&address).await?;
                    let cutoff =
                        i64::try_from(client.fetch_block_height().await?)? - i64::from(delay);
                    let pool = pool.get_or_try_init(&connect).await?;
                    let balance = balance
                        .checked_add(request.change)
                        .ok_or_else(|| anyhow::anyhow!("Invalid observed balance"))?;
                    measure(pool.clone(), usize::try_from(balance)?, cutoff).await
                });
                match result {
                    Ok(values) => *latest.lock().unwrap() = Some((request, values)),
                    Err(_) => tracing::warn!("Inscription observation unavailable"),
                }
            }
        })?;
        Ok(Self { iteration, requests })
    }

    pub fn invalidate(&self) {
        self.iteration.fetch_add(1, Ordering::Release);
    }

    pub fn refresh(&self, inscriber: &Inscriber, budget: Duration) {
        // Sender reveals have no recipient. Their fee-payer output is the only change.
        let change = inscriber
            .context
            .fifo_queue
            .iter()
            .map(|req| u128::from(req.fee_payer_ctx.fee_payer_utxo_value.to_sat()))
            .sum();
        let request = Request {
            iteration: self.iteration.load(Ordering::Acquire),
            expires: Instant::now() + budget,
            change,
        };
        // The rendezvous channel has no backlog, even when the previous call never returns.
        let _ = self.requests.try_send(request);
    }
}

// Vise requires a literal prefix for each registered group.
// Both roles use the same labels and one read-only transaction, but have different batch tables.
#[macro_export]
macro_rules! inscription_gauges {
    ($prefix:literal, $stage:ty, $db:ty, $blocks:ident $(, $pending:ident)?) => {
        #[derive(Debug, Clone, vise::Metrics)]
        #[metrics(prefix = $prefix)]
        struct SenderGauges {
            $(
                /// Requests awaiting their first submission, including work saved before a restart.
                $pending: vise::Gauge<usize>,
            )?
            /// Submitted requests awaiting confirmation.
            inflight_inscriptions: vise::Gauge<usize>,
            /// Earliest batch still overdue, or zero when none is overdue.
            report_blocked_l1_batch_inscription: vise::Gauge<usize>,
            /// Batch numbers observed in a single database snapshot.
            last_known_l1_block: vise::Family<$stage, vise::Gauge<usize>>,
            /// Satoshis in the inscription wallet, including pending change.
            #[metrics(labels = ["address"])]
            btc_sender_account_balance: vise::LabeledFamily<String, vise::Gauge<usize>>,
        }

        impl ViaBtcSenderMetrics {
            pub(super) fn track_inscription_confirmation(&self, created_at: chrono::NaiveDateTime) {
                if let Ok(delay) = chrono::Utc::now().signed_duration_since(created_at.and_utc()).to_std() {
                    self.inscription_confirmation_time.observe(delay);
                }
            }
        }

        pub(super) fn start_observer(
            client: Option<std::sync::Arc<dyn $crate::traits::BitcoinOps>>,
            inscriber: &$crate::inscriber::Inscriber,
            pool: &ConnectionPool<$db>,
            config: &zksync_config::ViaBtcSenderConfig,
        ) -> Option<$crate::inscriber::observer::SenderObserver> {
            let client = client?;
            #[vise::register]
            static COLLECTOR: vise::Collector<Option<SenderGauges>> = vise::Collector::new();
            let builder = ConnectionPool::<$db>::singleton(pool.database_url().clone());
            let label = config.wallet_address.clone();
            $crate::inscriber::observer::SenderObserver::start(
                &COLLECTOR,
                client,
                inscriber.inscriber_address().ok()?,
                config.stuck_inscription_block_number(),
                move || {
                    let builder = builder.clone();
                    async move { builder.build().await }
                },
                move |pool, balance, cutoff| SenderGauges::read(pool, label.clone(), balance, cutoff),
            )
            .inspect_err(|err| tracing::warn!("Cannot start inscription monitoring: {err}"))
            .ok()
        }

        impl SenderGauges {
            async fn read(
                pool: ConnectionPool<$db>,
                label: String,
                balance: usize,
                cutoff: i64,
            ) -> anyhow::Result<Self> {
                use anyhow::Context as _;

                let latency = METRICS.metrics_latency.start();
                let mut connection = pool.connection_tagged("via_inscription_observer").await?;
                let mut tx = connection.transaction_builder()?.set_readonly().build().await?;
                let (count, first, _queued) = tx.$blocks().pending_inscriptions(cutoff).await?;
                let values = Self::default();
                $(values.$pending.set(usize::try_from(_queued)?);)?
                values.inflight_inscriptions.set(usize::try_from(count)?);
                let first = first.context("No batch for overdue inscription")?;
                values.report_blocked_l1_batch_inscription.set(usize::try_from(first)?);
                values.btc_sender_account_balance[&label].set(balance);
                values.read_batch_numbers(&mut tx).await?;
                tx.commit().await?;
                anyhow::ensure!(
                    connection.via_l1_block_dal().has_reorg_in_progress().await?.is_none(),
                    "Bitcoin recovery in progress"
                );
                latency.observe();
                Ok(values)
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use vise::{Format, Gauge, Registry};

    use super::*;
    use crate::{inscriber::test_utils::get_mock_inscriber_and_conditions, traits::MockBitcoinOps};

    #[derive(Debug, Clone, Metrics)]
    struct Sample {
        observed: Gauge<usize>,
    }

    #[test]
    fn a_stalled_read_cannot_queue_work_refresh_a_pause_or_hold_the_sender_runtime() {
        const LIMIT: Duration = Duration::from_secs(5);
        static COLLECTOR: Collector<Option<Sample>> = Collector::new();
        let mut registry = Registry::empty();
        registry.register_collector(&COLLECTOR);
        let observed = || {
            let mut out = String::new();
            registry.encode(&mut out, Format::Prometheus).unwrap();
            out.lines().find(|line| line.starts_with("observed ")).map(str::to_owned)
        };
        let (entered, calls) = channel();
        let (resume, wait) = channel();
        let mut rpc = MockBitcoinOps::new();
        rpc.expect_get_balance().returning(move |_| {
            entered.send(()).unwrap();
            wait.recv_timeout(LIMIT).unwrap()
        });
        rpc.expect_fetch_block_height().return_const(Ok(7));
        let (measuring, queries) = channel();
        let (publish, response) = channel();
        let address =
            get_mock_inscriber_and_conditions(Default::default()).inscriber_address().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let observer = runtime.block_on(async {
            SenderObserver::start(
                &COLLECTOR,
                Arc::new(rpc),
                address,
                6,
                || async { Ok(()) },
                move |(), balance, cutoff| {
                    measuring.send((balance, cutoff)).unwrap();
                    let ok = response.recv_timeout(LIMIT).unwrap();
                    async move {
                        anyhow::ensure!(ok, "Synthetic SQL error");
                        let metrics = Sample::default();
                        metrics.observed.set(balance);
                        Ok(metrics)
                    }
                },
            )
            .unwrap()
        });
        let start = |budget| {
            let deadline = Instant::now() + LIMIT;
            while observer
                .requests
                .try_send(Request {
                    iteration: observer.iteration.load(Ordering::Acquire),
                    expires: Instant::now() + budget,
                    change: 0,
                })
                .is_err()
            {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            calls.recv_timeout(LIMIT).unwrap();
        };
        assert_eq!(observed(), None);
        start(LIMIT);
        for _ in 0..10 {
            observer.invalidate();
            assert!(observer
                .requests
                .try_send(Request { iteration: 0, expires: Instant::now() + LIMIT, change: 1 })
                .is_err());
        }
        assert_eq!(observed(), None);
        resume.send(Ok(9)).unwrap();
        assert_eq!(queries.recv_timeout(LIMIT).unwrap(), (9, 1));
        publish.send(true).unwrap();

        start(Duration::ZERO);
        assert_eq!(observed(), None);
        resume.send(Ok(8)).unwrap();
        assert_eq!(queries.recv_timeout(LIMIT).unwrap(), (8, 1));
        publish.send(true).unwrap();
        start(LIMIT);
        assert_eq!(observed(), None);
        resume.send(Ok(0)).unwrap();
        assert_eq!(queries.recv_timeout(LIMIT).unwrap(), (0, 1));
        publish.send(true).unwrap();
        let deadline = Instant::now() + LIMIT;
        while observed().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(observed().as_deref(), Some("observed 0"));
        observer.invalidate();
        start(LIMIT);
        resume.send(Err(crate::types::BitcoinError::Rpc("offline".into()))).unwrap();
        start(LIMIT);
        assert_eq!(observed(), None);
        resume.send(Ok(2)).unwrap();
        assert_eq!(queries.recv_timeout(LIMIT).unwrap(), (2, 1));
        publish.send(false).unwrap();
        start(LIMIT);
        assert_eq!(observed(), None);
        resume.send(Ok(3)).unwrap();
        assert_eq!(queries.recv_timeout(LIMIT).unwrap(), (3, 1));
        drop(observer);
        drop(runtime);
        publish.send(true).unwrap();
        assert!(calls.recv_timeout(LIMIT).is_err());
        assert_eq!(observed(), None);
    }
}
