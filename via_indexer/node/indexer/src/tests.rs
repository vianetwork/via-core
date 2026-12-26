use std::{fmt::Debug, sync::Arc, time::Duration};

use anyhow::Context;
use bitcoin::{absolute::LockTime, secp256k1::Secp256k1, Address, Network, Transaction};
use via_btc_client::{bootstrap::ViaBootstrap, types::BitcoinError};
use via_indexer_dal::{
    via_indexer_dal::{History, HistoryStop, IncompleteHistory, HISTORY_OWNER},
    ConnectionPool, Indexer, IndexerDal,
};
use via_test_utils::{
    bitcoin_chain::{self, fixture_wallets, keypair, p2wpkh, Chain},
    bitcoin_rpc::BitcoinRpcServer,
};
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};
use zksync_types::{
    btc_block::{BitcoinBlock, ReplacedBlock, ScanCheckpoint},
    via_wallet::{SystemWallets, SystemWalletsDetails},
};

use crate::{startup, L1Indexer, ReplayPending, MODULE};

mod dependencies;
mod fork_limits;
mod recovery;

type SharedChain = Arc<std::sync::Mutex<Chain>>;

// Snapshot and prepared statement checks must read on the session that owns them.
async fn deposits_on(session: &mut sqlx::PgConnection, table: &str) -> sqlx::Result<Vec<String>> {
    let query = format!("SELECT encode(tx_id, 'hex') FROM {table} ORDER BY priority_id");
    sqlx::query_scalar(&query).fetch_all(session).await
}

#[track_caller]
pub(super) fn assert_error(result: anyhow::Result<impl Debug>, reason: &str) -> anyhow::Error {
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains(reason), "expected {reason:?}, got {error:#}");
    error
}

#[track_caller]
pub(super) fn assert_retry(result: anyhow::Result<impl Debug>, reason: &str) {
    let error = assert_error(result, reason);
    assert!(!error.is::<ReplacedBlock>(), "{error:#}");
}

#[track_caller]
fn assert_replay_pending(result: anyhow::Result<()>, block: BitcoinBlock) {
    let error = result.unwrap_err();
    assert!(error.is::<ReplayPending>(), "{error:#}");
    assert_eq!(error.downcast_ref::<ReplacedBlock>().map(|r| r.0), Some(block), "{error:#}");
}

fn bootstrapped_chain() -> (Chain, ViaGenesisConfig, SystemWallets) {
    let mut chain = Chain::default();
    let wallets = fixture_wallets();
    let genesis = chain.bootstrap(&wallets);
    (chain, genesis, wallets)
}

fn server(chain: Chain) -> anyhow::Result<BitcoinRpcServer> {
    BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |_, request| {
        chain.answer(&request)
    })
}

fn reader(pool: &ConnectionPool<Indexer>, url: &str) -> L1Indexer {
    L1Indexer {
        client: bitcoin_chain::regtest_client(url),
        poll_interval: ViaBtcWatchConfig::for_tests().poll_interval(),
        pool: pool.clone(),
    }
}

pub(super) struct Fixture {
    genesis: ViaGenesisConfig,
    server: BitcoinRpcServer,
    pub(super) pool: ConnectionPool<Indexer>,
}

#[derive(Clone, Copy)]
enum Hold {
    Retry,
    Dispute,
}

impl Fixture {
    /// Bootstraps the indexer at block 1 with the fixture wallets, then lets `build` add blocks.
    async fn new(build: impl FnOnce(&mut Chain, &SystemWallets)) -> anyhow::Result<Self> {
        let (mut chain, genesis, wallets) = bootstrapped_chain();
        build(&mut chain, &wallets);
        Self::start(server(chain)?, genesis).await
    }

    pub(super) async fn empty(server: BitcoinRpcServer, genesis: ViaGenesisConfig) -> Self {
        Self { server, genesis, pool: ConnectionPool::test_pool().await }
    }

    async fn start(server: BitcoinRpcServer, genesis: ViaGenesisConfig) -> anyhow::Result<Self> {
        let fixture = Self::empty(server, genesis).await;
        fixture.open(false).await?;
        Ok(fixture)
    }

    async fn switchable(
        chain: Chain,
        genesis: ViaGenesisConfig,
    ) -> anyhow::Result<(Self, SharedChain)> {
        let source = Arc::new(std::sync::Mutex::new(chain));
        let active = source.clone();
        let server = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |_, req| {
            active.lock().unwrap().answer(&req)
        })?;
        Ok((Self::start(server, genesis).await?, source))
    }

    async fn late_proposal(height: u32) -> anyhow::Result<(Self, SharedChain)> {
        let old = fixture_wallets();
        let (mut chain, genesis, proposal, approval) = bridge_proposal(&old);
        let approved = chain.block(2, 0, vec![approval]);
        for n in 3..height {
            chain.block(n, 0, vec![]);
        }
        let late = chain.block(height, 0, vec![proposal, deposit(&old.bridge, 11)]);
        let (fixture, source) = Self::switchable(chain, genesis).await?;
        fixture.scan(&[2]).await?;
        let saved = fixture.position().await?;
        assert_eq!(saved.block.hash, approved);
        assert_eq!(saved.through().hash, late);
        Ok((fixture, source))
    }

    fn bootstrap_at(&self, path: &str) -> ViaBootstrap {
        let client = bitcoin_chain::regtest_client(&self.server.url(path));
        ViaBootstrap::new(client, self.genesis.clone())
    }

    async fn open(&self, restart_indexing: bool) -> anyhow::Result<()> {
        startup::initialize(&self.pool, &self.bootstrap_at("init"), restart_indexing).await
    }

    /// Restart and poll through the same endpoint, including its simulated failures.
    pub(super) async fn restart(&self, path: &str) -> anyhow::Result<()> {
        let bootstrap = self.bootstrap_at(path);
        let client = bootstrap.client.clone();
        L1Indexer::new(ViaBtcWatchConfig::for_tests(), bootstrap, client, self.pool.clone())
            .await?
            .loop_iteration(self.pool.connection().await?)
            .await
    }

    async fn reopen_wallets(&self) -> anyhow::Result<SystemWallets> {
        self.open(false).await?;
        self.wallets_after(self.position().await?.block.height.into()).await
    }

    async fn reject_first_stop(
        &self,
        run: impl std::future::Future<Output = anyhow::Result<()>>,
        switch_back: impl FnOnce(),
    ) -> anyhow::Result<anyhow::Error> {
        let mut storage = self.pool.connection().await?;
        // The sequence survives rollback and reveals when the first commit is waiting.
        sqlx::raw_sql(
            "CREATE SEQUENCE stop_attempts;
             CREATE FUNCTION refuse_stop() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF nextval('stop_attempts') = 1 THEN
                     PERFORM pg_advisory_xact_lock(762);
                     RAISE EXCEPTION 'stop refused';
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE CONSTRAINT TRIGGER refuse_stop AFTER UPDATE ON indexer_metadata
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_stop()",
        )
        .execute(storage.conn())
        .await?;
        let mut barrier = storage.start_transaction().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(762)").execute(barrier.conn()).await?;
        let release = async {
            while !sqlx::query_scalar::<_, bool>("SELECT is_called FROM stop_attempts")
                .fetch_one(barrier.conn())
                .await?
            {
                tokio::task::yield_now().await;
            }
            switch_back();
            barrier.commit().await?;
            anyhow::Ok(())
        };
        let (result, released) =
            tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(run, release) })
                .await?;
        released?;
        Ok(result.unwrap_err())
    }

    async fn reject_commit(&self) -> anyhow::Result<()> {
        // Fail at commit so the test observes rollback after every payment and wallet write.
        // Adapted from the main node's deferred trigger test (history uses indexer_metadata).
        // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/node/via_btc_watch/src/test/checkpoint.rs#L488-L507
        self.execute("CREATE FUNCTION reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_commit AFTER UPDATE ON indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_commit();")
            .await?;
        Ok(())
    }

    async fn allow_commit(&self) -> anyhow::Result<()> {
        self.execute(
            "DROP TRIGGER reject_commit ON indexer_metadata; DROP FUNCTION reject_commit();",
        )
        .await?;
        Ok(())
    }

    async fn with_deposit() -> anyhow::Result<(Self, String)> {
        let payment = bitcoin_chain::deposit(&fixture_wallets().bridge);
        let id = payment.compute_txid().to_string();
        let fixture = Self::new(|chain, _| {
            chain.block(2, 0, vec![payment]);
        })
        .await?;
        fixture.scan(&[2]).await?;
        assert_eq!(fixture.deposits().await?, [id.as_str()]);
        Ok((fixture, id))
    }

    async fn position(&self) -> anyhow::Result<ScanCheckpoint> {
        let mut storage = self.pool.connection().await?;
        storage.via_indexer_dal().read_checkpoint(MODULE).await?.context("Missing scan position")
    }

    async fn rewind_position(&self, saved: ScanCheckpoint) -> anyhow::Result<()> {
        let mut storage = self.pool.connection().await?;
        storage.via_indexer_dal().advance_checkpoint(MODULE, saved, &Default::default()).await?;
        Ok(())
    }

    async fn deposits(&self) -> anyhow::Result<Vec<String>> {
        self.deposit_ids("deposits").await
    }

    async fn assert_paused(&self, reason: &str, hold: Hold) -> anyhow::Result<()> {
        // A retryable restore error must abort startup before the reader can poll.
        // A dispute can first be discovered while planning or publishing the repair.
        match hold {
            Hold::Retry => assert_error(self.open(false).await, reason),
            Hold::Dispute => assert_error(self.recover().await, reason),
        };
        // The unique pending repair must survive even if its identity no longer matches the copy.
        let sql = "SELECT m.stopped, p.conflict, (SELECT count(*) FROM archived_blocks)
                   FROM history_repairs p JOIN indexer_metadata m USING (module)
                   WHERE p.published_at IS NULL";
        let (stopped, conflict, archived): (bool, Option<String>, i64) = self.row(sql).await?;
        assert_eq!((stopped, archived), (true, 0));
        match hold {
            Hold::Retry => assert_eq!(conflict, None),
            Hold::Dispute => {
                assert!(conflict.as_ref().is_some_and(|c| c.contains(reason)), "{conflict:?}");
            }
        }
        Ok(())
    }

    async fn poll(&self) -> anyhow::Result<()> {
        self.poll_at(&self.server.url("poll")).await
    }

    /// Runs one iteration of a new reader against `url`, which may misreport the chain.
    async fn poll_at(&self, url: &str) -> anyhow::Result<()> {
        reader(&self.pool, url).loop_iteration(self.pool.connection().await?).await
    }

    async fn recover(&self) -> anyhow::Result<()> {
        self.open(false).await?;
        let reader = reader(&self.pool, &self.server.url("recovery"));
        for _ in 0..10 {
            reader.loop_iteration(self.pool.connection().await?).await?;
            if !self.stopped().await? {
                return Ok(());
            }
        }
        anyhow::bail!("History did not complete recovery")
    }

    async fn stopped(&self) -> anyhow::Result<bool> {
        let (stopped,) = self.row("SELECT stopped FROM indexer_metadata").await?;
        Ok(stopped)
    }

    /// Reads committed state on a separate connection, including while a writer holds its transaction.
    async fn row<T>(&self, sql: &str) -> anyhow::Result<T>
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
    {
        Ok(sqlx::query_as(sql).fetch_one(self.pool.connection().await?.conn()).await?)
    }

    /// Runs test SQL on its own connection and returns the number of rows it changed.
    async fn execute(&self, statements: &str) -> anyhow::Result<u64> {
        let mut storage = self.pool.connection().await?;
        Ok(sqlx::raw_sql(statements).execute(storage.conn()).await?.rows_affected())
    }

    /// Deposit transaction IDs in visible, replayed or archived history.
    async fn deposit_ids(&self, table: &str) -> anyhow::Result<Vec<String>> {
        Ok(deposits_on(self.pool.connection().await?.conn(), table).await?)
    }

    /// Runs one iteration per entry of `checkpoints` and checks where each one stops.
    async fn scan(&self, checkpoints: &[u64]) -> anyhow::Result<()> {
        let reader = reader(&self.pool, &self.server.url("reader"));
        for &checkpoint in checkpoints {
            reader.loop_iteration(self.pool.connection().await?).await?;
            assert_eq!(self.checkpoint().await?, checkpoint);
        }
        Ok(())
    }

    async fn check_changed_successor(
        &self,
        source: SharedChain,
        changed: u32,
        displaced: BitcoinBlock,
        checkpoint: u64,
    ) -> anyhow::Result<()> {
        // Only one header reply names the replacement. Restart sees the original branch.
        let server = BitcoinRpcServer::new(None, false, move |_, req| {
            let mut chain = source.lock().unwrap();
            if req["method"] == "getblockheader"
                && req["params"][0] == serde_json::json!(chain.canonical[&(changed - 1)])
            {
                let active = chain.canonical.clone();
                for n in changed..=*active.keys().max().unwrap() {
                    chain.block(n, 9, vec![]);
                }
                let reply = chain.answer(&req);
                chain.canonical = active;
                return reply;
            }
            chain.answer(&req)
        })?;
        assert_replay_pending(self.poll_at(&server.url("reader")).await, displaced);
        self.assert_stopped_at(checkpoint).await
    }

    async fn assert_stopped_at(&self, height: u64) -> anyhow::Result<()> {
        assert_error(self.open(false).await, "original branch returned");
        assert_eq!(self.checkpoint().await?, height);
        assert!(self.deposits().await?.is_empty());
        Ok(())
    }

    async fn wallets_after(&self, block: i64) -> anyhow::Result<SystemWallets> {
        let raw =
            self.pool.connection().await?.via_indexer_dal().get_system_wallets_raw(block).await?;
        SystemWallets::try_from(raw.with_context(|| format!("No wallets at block {block}"))?)
    }

    async fn checkpoint(&self) -> anyhow::Result<u64> {
        let mut storage = self.pool.connection().await?;
        let height: Option<i64> = sqlx::query_scalar(
            "SELECT last_indexer_l1_block FROM indexer_metadata WHERE module = $1",
        )
        .bind(MODULE)
        .fetch_optional(storage.conn())
        .await?;
        Ok(height.unwrap_or_default().try_into()?)
    }
}

fn bridge_proposal(old: &SystemWallets) -> (Chain, ViaGenesisConfig, Transaction, Transaction) {
    let mut chain = Chain::default();
    let genesis = chain.bootstrap(old);
    let (proposal, approval) = chain.bridge_update(&old.governance, &taproot(4), &old.verifiers);
    (chain, genesis, proposal, approval)
}

fn mined_bridge_proposal(old: &SystemWallets) -> (Chain, ViaGenesisConfig, Transaction) {
    let (mut chain, genesis, proposal, approval) = bridge_proposal(old);
    chain.block(2, 0, vec![proposal]);
    (chain, genesis, approval)
}

fn taproot(seed: u8) -> Address {
    Address::p2tr(&Secp256k1::new(), keypair(seed).x_only_public_key().0, None, Network::Regtest)
}

/// A deposit to `bridge`, made unique by `nonce`.
fn deposit(bridge: &Address, nonce: u32) -> Transaction {
    let mut tx = bitcoin_chain::deposit(bridge);
    tx.lock_time = LockTime::from_consensus(nonce);
    tx
}

#[tokio::test]
async fn invalid_wallets_do_not_cancel_valid_changes_in_the_same_block() -> anyhow::Result<()> {
    let foreign =
        Address::p2wpkh(&bitcoin::CompressedPublicKey(keypair(7).public_key()), Network::Bitcoin);
    let next = SystemWallets {
        governance: Address::p2wsh(bitcoin::Script::from_bytes(&[0x51]), Network::Regtest),
        sequencer: p2wpkh(2),
        bridge: taproot(3),
        verifiers: vec![p2wpkh(4), p2wpkh(5)],
    };
    let fixture = Fixture::new(|chain, old| {
        let gov = &old.governance;
        let mut block = Vec::new();
        for address in [&foreign, &taproot(6), &next.governance] {
            block.push(chain.governance_update(gov, address));
        }
        for address in [&next.sequencer, &foreign, &next.governance] {
            let payload = format!("VIA_PROTOCOL:SEQ\0{address}");
            block.push(chain.approval(gov, payload.as_bytes()));
        }
        for (bridge, members) in [
            (p2wpkh(9), vec![p2wpkh(8)]),
            (taproot(9), vec![p2wpkh(8), foreign]),
            (taproot(9), vec![taproot(8)]),
            (taproot(9), vec![p2wpkh(8), p2wpkh(8)]),
            (taproot(9), vec![]),
            (next.bridge.clone(), next.verifiers.clone()),
        ] {
            let (proposal, approval) = chain.bridge_update(gov, &bridge, &members);
            block.extend([proposal, approval]);
        }
        let mut malformed = bitcoin_chain::inscription(
            via_btc_client::types::UPGRADE_BRIDGE_MSG.as_bytes(),
            vec![
                p2wpkh(8).to_string().into_bytes(),
                vec![0xff],
                taproot(9).to_string().into_bytes(),
            ],
        );
        malformed.lock_time = LockTime::from_consensus(123);
        let approval = chain.approve_bridge(gov, &malformed);
        block.extend([approval, malformed]);
        chain.block(2, 0, block);
    })
    .await?;
    fixture.scan(&[2]).await?;
    assert_eq!(fixture.wallets_after(2).await?, next);
    assert_eq!(fixture.reopen_wallets().await?, next);
    Ok(())
}

#[tokio::test]
async fn rotation_applies_from_next_block_and_new_governance_authorizes_next_rotation(
) -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (governance, bridge, verifiers) = (p2wpkh(2), taproot(3), vec![p2wpkh(4), p2wpkh(5)]);
    let deposits: Vec<_> =
        (1..=5).map(|nonce| deposit(&old.bridge, nonce)).chain([deposit(&bridge, 6)]).collect();
    let fixture = Fixture::new(|chain, old| {
        let rotate_governance = chain.governance_update(&old.governance, &governance);
        let (proposal, rotate_bridge) = chain.bridge_update(&governance, &bridge, &verifiers);
        let stale_governance = chain.governance_update(&old.governance, &p2wpkh(9));
        chain.block(2, 0, vec![deposits[0].clone()]);
        chain.block(3, 0, vec![deposits[1].clone(), rotate_governance, deposits[2].clone()]);
        chain.block(4, 0, vec![rotate_bridge, stale_governance, deposits[3].clone(), proposal]);
        chain.block(5, 0, deposits[4..].to_vec());
    })
    .await?;
    fixture.scan(&[3, 4, 5]).await?;

    assert_eq!(
        fixture.wallets_after(3).await?,
        SystemWallets { governance: governance.clone(), ..old.clone() }
    );
    assert_eq!(
        fixture.wallets_after(5).await?,
        SystemWallets { bridge, verifiers, governance, ..old }
    );
    let expected: Vec<_> =
        [0, 1, 2, 3, 5].iter().map(|&i| deposits[i].compute_txid().to_string()).collect();
    assert_eq!(fixture.deposits().await?, expected);
    Ok(())
}

#[tokio::test]
async fn failed_commit_keeps_wallets_and_checkpoint_then_retry_succeeds() -> anyhow::Result<()> {
    let governance = p2wpkh(2);
    let (mut chain, genesis, old) = bootstrapped_chain();
    let payment = deposit(&old.bridge, 1);
    let rotate = chain.governance_update(&old.governance, &governance);
    chain.block(2, 0, vec![rotate, payment.clone()]);
    let (fixture, active) = Fixture::switchable(chain, genesis).await?;
    let reader = reader(&fixture.pool, &fixture.server.url("reader"));
    fixture.reject_commit().await?;

    let error = reader.loop_iteration(fixture.pool.connection().await?).await.unwrap_err();
    assert!(error.to_string().contains("commit rejected"), "{error:#}");
    assert!(!error.is::<ReplacedBlock>(), "{error:#}");
    assert_eq!(fixture.checkpoint().await?, 1);
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    assert!(fixture.deposits().await?.is_empty());

    let original = active.lock().unwrap().canonical.clone();
    active.lock().unwrap().block(1, 1, vec![]);
    let result = reader.loop_iteration(fixture.pool.connection().await?).await;
    let error = assert_error(result, "commit rejected");
    assert!(!error.is::<ReplayPending>());
    let error =
        HistoryStop::retry(&fixture.pool, error, Duration::from_secs(60), std::future::ready(()))
            .await;
    assert!(error.to_string().contains("stop unconfirmed"));
    assert!(!fixture.stopped().await?);
    assert_eq!(error.downcast::<ReplacedBlock>()?.0.hash, original[&1]);
    active.lock().unwrap().canonical = original;

    fixture.allow_commit().await?;
    reader.loop_iteration(fixture.pool.connection().await?).await?;
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.wallets_after(2).await?.governance, governance);
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_delayed_stop_must_match_the_whole_history_checkpoint() -> anyhow::Result<()> {
    let (fixture, _) = Fixture::late_proposal(3).await?;
    let saved = fixture.position().await?;
    let mut storage = fixture.pool.connection().await?;
    let block = saved.block;
    let proposal = saved.required.unwrap();
    for (block, required) in [
        (BitcoinBlock { height: block.height - 1, ..block }, Some(proposal)),
        (BitcoinBlock { hash: proposal.hash, ..block }, Some(proposal)),
        (block, None),
        (block, Some(BitcoinBlock { hash: block.hash, ..proposal })),
        (block, Some(BitcoinBlock { height: proposal.height + 1, ..proposal })),
    ] {
        let stale = ScanCheckpoint { block, required };
        let owner = HISTORY_OWNER.begin(&mut storage).await?;
        assert_error(
            HistoryStop::Replaced(saved.through()).commit(owner, MODULE, stale).await,
            "Changed history checkpoint",
        );
        assert_eq!(fixture.position().await?, saved);
    }
    let mut plan = None;
    for _ in 0..2 {
        let owner = HISTORY_OWNER.begin(&mut storage).await?;
        HistoryStop::Replaced(saved.through()).commit(owner, MODULE, saved).await?;
        let mut reader = HISTORY_OWNER.begin(&mut storage).await?;
        let Some(History::Repair(repair)) = reader.via_indexer_dal().history(MODULE).await? else {
            anyhow::bail!("Missing repair after a confirmed stop");
        };
        reader.rollback().await?;
        assert_eq!(repair.original, saved);
        assert_eq!(*plan.get_or_insert(repair.id), repair.id);
    }
    fixture.assert_stopped_at(2).await?;
    // A concurrent stop cannot erase the dispute, and a lost reply must not replace its reason.
    for reason in ["first disagreement", "later disagreement"] {
        let owner = HISTORY_OWNER.begin(&mut storage).await?;
        HistoryStop::Disputed(reason).commit(owner, MODULE, saved).await?;
        fixture.assert_paused("first disagreement", Hold::Dispute).await?;
    }
    Ok(())
}

#[tokio::test]
async fn rejected_history_stop_survives_switch_back_at_startup_and_while_polling(
) -> anyhow::Result<()> {
    for startup in [false, true] {
        let (fixture, active) = Fixture::late_proposal(3).await?;
        let original = active.lock().unwrap().canonical[&3];
        active.lock().unwrap().block(3, 10, vec![]);
        let (_stop, receiver) = tokio::sync::watch::channel(false);
        let run = async {
            if startup {
                fixture.open(false).await
            } else {
                reader(&fixture.pool, &fixture.server.url("reader")).run(receiver).await
            }
        };
        let error = fixture
            .reject_first_stop(run, || {
                active.lock().unwrap().canonical.insert(3, original);
            })
            .await?;
        assert_eq!(error.downcast::<ReplacedBlock>()?.0.hash, original);
        fixture.assert_stopped_at(2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn reused_bridge_proposal_rotates_again() -> anyhow::Result<()> {
    let next = SystemWallets {
        bridge: taproot(3),
        verifiers: vec![p2wpkh(4), p2wpkh(5)],
        ..fixture_wallets()
    };
    let fixture = Fixture::new(|chain, old| {
        chain.reapprove_bridge(old, &next);
    })
    .await?;
    fixture.scan(&[2, 3, 4]).await?;

    assert_eq!(fixture.wallets_after(3).await?, fixture_wallets());
    assert_eq!(fixture.wallets_after(4).await?, next);
    Ok(())
}

#[tokio::test]
async fn competing_governance_changes_write_nothing_and_leave_the_bridge_pair_independent(
) -> anyhow::Result<()> {
    let bridge = taproot(3);
    let verifiers = vec![p2wpkh(4), p2wpkh(5)];
    let fixture = Fixture::new(|chain, old| {
        let away = chain.governance_update(&old.governance, &p2wpkh(2));
        let back = chain.governance_update(&old.governance, &old.governance);
        chain.block(2, 0, vec![away, back]);
        let first = chain.governance_update(&old.governance, &p2wpkh(6));
        let second = chain.governance_update(&old.governance, &p2wpkh(6));
        let (proposal, approval) = chain.bridge_update(&old.governance, &bridge, &verifiers);
        chain.block(3, 0, vec![first, proposal, second, approval]);
    })
    .await?;
    fixture.scan(&[2, 3]).await?;

    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    let sql = "SELECT count(*) FROM via_wallets WHERE l1_block_number > 1";
    let (rows,): (i64,) = fixture.row(sql).await?;
    assert_eq!(rows, 2, "only the bridge and its verifier set may change");
    assert_eq!(
        fixture.wallets_after(3).await?,
        SystemWallets { bridge, verifiers, ..fixture_wallets() }
    );
    Ok(())
}

#[tokio::test]
async fn failed_reset_keeps_history_when_bootstrap_has_no_verifiers() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    let mut chain = Chain::default();
    let genesis = chain.bootstrap(&SystemWallets { verifiers: vec![], ..fixture_wallets() });
    let reset = Fixture { genesis, server: server(chain)?, pool: fixture.pool.clone() };

    let result = reset.open(true).await;
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.deposits().await?, [payment]);
    assert_eq!(fixture.reopen_wallets().await?, fixture_wallets());
    assert_error(result, "No addresses for Verifier");
    Ok(())
}

#[tokio::test]
async fn startup_preserves_each_kind_of_history_ahead_of_the_saved_block() -> anyhow::Result<()> {
    let old = fixture_wallets();
    for kind in ["deposit", "withdrawal", "wallet"] {
        let fixture = Fixture::new(|chain, wallets| {
            let tx = match kind {
                "deposit" => deposit(&wallets.bridge, 1),
                "withdrawal" => crate::withdrawal_restart::payment(chain, &wallets.bridge, &[1, 2]),
                _ => chain.governance_update(&wallets.governance, &p2wpkh(2)),
            };
            chain.block(2, 0, vec![tx]);
        })
        .await?;
        let first = fixture.position().await?;
        fixture.scan(&[2]).await?;
        let wallets = fixture.reopen_wallets().await?;
        assert_eq!(wallets != old, kind == "wallet");

        // Even when Bitcoin has not changed, keep the old view until the new one agrees.
        fixture.rewind_position(first).await?;
        fixture.open(false).await?;
        assert!(fixture.stopped().await?, "{kind}");
        assert_eq!(fixture.checkpoint().await?, 1);
        assert_eq!(fixture.wallets_after(2).await?, wallets);
        assert_eq!(fixture.deposits().await?.len(), usize::from(kind == "deposit"));
        let sql = "SELECT count(*) FROM withdrawals WHERE block_number = 2";
        let (outputs,): (i64,) = fixture.row(sql).await?;
        assert_eq!(outputs, if kind == "withdrawal" { 2 } else { 0 });
        fixture.recover().await?;
        assert_eq!(fixture.checkpoint().await?, 2);
        assert_eq!(fixture.reopen_wallets().await?, wallets);
        assert!(!fixture.stopped().await?);
    }
    Ok(())
}

#[tokio::test]
async fn missing_progress_never_resets_existing_history() -> anyhow::Result<()> {
    for (damage, expected) in [
        ("UPDATE indexer_metadata SET last_indexer_l1_block = 0", (1, 4, 1, 2)),
        ("TRUNCATE indexer_metadata", (0, 4, 1, 2)),
        (
            "TRUNCATE via_wallets, deposits, withdrawals;
             UPDATE indexer_metadata SET last_indexer_l1_block = 0",
            (1, 0, 0, 0),
        ),
        // Headers alone would prevent startup even if the remaining rows went undetected.
        ("TRUNCATE indexer_metadata, history_blocks, deposits, withdrawals", (0, 4, 0, 0)),
        ("TRUNCATE indexer_metadata, history_blocks, via_wallets, withdrawals", (0, 0, 1, 0)),
        ("TRUNCATE indexer_metadata, history_blocks, via_wallets, deposits", (0, 0, 0, 2)),
    ] {
        let fixture = Fixture::new(|chain, old| {
            let payment = crate::withdrawal_restart::payment(chain, &old.bridge, &[1, 1]);
            chain.block(2, 0, vec![deposit(&old.bridge, 1), payment]);
        })
        .await?;
        fixture.scan(&[2]).await?;
        fixture.execute(damage).await?;

        assert_error(fixture.open(false).await, "Missing or zero history checkpoint");
        let sql =
            "SELECT (SELECT count(*) FROM indexer_metadata), (SELECT count(*) FROM via_wallets),
                    (SELECT count(*) FROM deposits), (SELECT count(*) FROM withdrawals)";
        let rows: (i64, i64, i64, i64) = fixture.row(sql).await?;
        assert_eq!(rows, expected, "{damage}");
        assert_eq!(fixture.checkpoint().await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn writing_a_checkpoint_must_affect_one_row() -> anyhow::Result<()> {
    let fixture = Fixture::new(|_, _| {}).await?;
    let mut storage = fixture.pool.connection().await?;
    let saved = fixture.position().await?;
    let duplicate = storage.via_indexer_dal().init_checkpoint(MODULE, saved).await.unwrap_err();
    assert!(duplicate.inner().as_database_error().unwrap().is_unique_violation(), "{duplicate}");
    assert_eq!(fixture.checkpoint().await?, 1);
    sqlx::query("DELETE FROM indexer_metadata").execute(storage.conn()).await?;
    assert_error(fixture.rewind_position(saved).await, "Missing or stopped Bitcoin checkpoint");
    let owner = HISTORY_OWNER.begin(&mut storage).await?;
    let result = HistoryStop::Replaced(saved.block).commit(owner, MODULE, saved).await;
    let error = assert_error(result, "Missing history checkpoint");
    assert_eq!(error.downcast::<ReplacedBlock>()?.0, saved.block);
    assert_eq!(fixture.checkpoint().await?, 0);
    Ok(())
}

#[tokio::test]
async fn invalid_checkpoints_cannot_wrap_to_a_known_wallet_height() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    for bad_height in [-1, i64::from(u32::MAX) + 2] {
        let update = format!("UPDATE indexer_metadata SET last_indexer_l1_block = {bad_height}");
        fixture.execute(&update).await?;
        assert_error(fixture.open(false).await, "Invalid history checkpoint");
        assert_error(fixture.poll().await, "Invalid history checkpoint");
        assert_eq!(fixture.deposits().await?, [payment.as_str()]);
    }
    Ok(())
}

#[tokio::test]
async fn undated_rotation_prevents_resume_and_implicit_reset() -> anyhow::Result<()> {
    let bridge = taproot(3);
    let deposit = deposit(&fixture_wallets().bridge, 1);
    let fixture = Fixture::new(|chain, old| {
        let payment = crate::withdrawal_restart::payment(chain, &old.bridge, &[1, 1]);
        let (proposal, approval) = chain.bridge_update(&old.governance, &bridge, &old.verifiers);
        chain.block(2, 0, vec![deposit.clone(), payment]);
        chain.block(3, 0, vec![proposal, approval]);
    })
    .await?;
    fixture.scan(&[3]).await?;

    // The old reader saved the rotation before its checkpoint. Both wallets migrated at height zero.
    fixture.execute("UPDATE indexer_metadata SET last_indexer_l1_block = 2").await?;
    fixture.execute("UPDATE via_wallets SET l1_block_number = 0").await?;

    for checkpoint in [2, 0] {
        if checkpoint == 0 {
            fixture.execute("DELETE FROM indexer_metadata").await?;
        }
        let error = fixture.open(false).await.unwrap_err();
        assert!(error.to_string().contains("Undated wallet in via_wallets"), "{error:#}");
        assert_eq!(fixture.checkpoint().await?, checkpoint);
        assert_eq!(fixture.wallets_after(0).await?.bridge, bridge);
        assert_eq!(fixture.deposits().await?, [deposit.compute_txid().to_string()]);
        let outputs: Vec<i64> = sqlx::query_scalar("SELECT vout FROM withdrawals ORDER BY vout")
            .fetch_all(fixture.pool.connection().await?.conn())
            .await?;
        assert_eq!(outputs, [0, 1]);
    }
    Ok(())
}

#[tokio::test]
async fn only_an_explicit_reset_replaces_mixed_height_wallets() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    let legacy = SystemWallets { governance: p2wpkh(2), bridge: taproot(3), ..fixture_wallets() };
    let mut storage = fixture.pool.connection().await?;

    // An older writer could hide a new bridge behind the current one by omitting the height.
    let error =
        sqlx::query("INSERT INTO via_wallets (role, address, tx_hash) VALUES ('Bridge', $1, $2)")
            .bind(legacy.bridge.to_string())
            .bind(&payment)
            .execute(storage.conn())
            .await
            .unwrap_err();
    assert_eq!(error.as_database_error().unwrap().kind(), sqlx::error::ErrorKind::NotNullViolation);

    storage
        .via_indexer_dal()
        .insert_wallets(&SystemWalletsDetails::try_from(legacy.clone())?, 0)
        .await?;

    let error = fixture.open(false).await.unwrap_err();
    assert!(error.to_string().contains("Undated wallet in via_wallets"), "{error:#}");
    assert_eq!(fixture.wallets_after(0).await?, legacy);
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.deposits().await?, [payment]);

    fixture.open(true).await?;
    assert!(storage.via_indexer_dal().get_system_wallets_raw(0).await?.is_none());
    assert_eq!(fixture.wallets_after(i64::MAX).await?, fixture_wallets());
    assert_eq!(fixture.reopen_wallets().await?, fixture_wallets());
    assert_eq!(fixture.checkpoint().await?, 1);
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn height_only_upgrade_preserves_payments_and_refuses_a_guessed_hash() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    // Only records that predate the constraint can have a null block hash.
    let damage = "ALTER TABLE indexer_metadata DROP CONSTRAINT bitcoin_checkpoint_has_hash;
                  UPDATE indexer_metadata SET last_indexer_l1_hash = NULL";
    fixture.execute(damage).await?;
    assert_error(fixture.open(false).await, "no block hash");
    assert_eq!(fixture.deposits().await?, [payment]);
    let sql = "SELECT last_indexer_l1_hash FROM indexer_metadata";
    assert_eq!(fixture.row::<(Option<String>,)>(sql).await?, (None,));
    Ok(())
}

#[tokio::test]
async fn replacement_at_the_same_tip_is_repaired_without_restarting_the_runner(
) -> anyhow::Result<()> {
    let (mut chain, genesis, old) = bootstrapped_chain();
    let payment = deposit(&old.bridge, 12);
    let first = chain.block(2, 0, vec![payment.clone()]);
    let replacement = chain.block(2, 1, vec![]);
    chain.canonical.insert(2, first);
    let (fixture, active) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[2]).await?;
    active.lock().unwrap().canonical.insert(2, replacement);
    let mut running = reader(&fixture.pool, &fixture.server.url("running"));
    running.poll_interval = Duration::from_millis(10);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let observe = async {
        while !fixture.deposits().await?.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop.send(true)?;
        anyhow::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::try_join!(running.run(receiver), observe)
    })
    .await??;
    assert!(!fixture.stopped().await?);
    fixture.open(false).await?;
    assert_eq!(fixture.checkpoint().await?, 2);
    active.lock().unwrap().canonical.insert(2, first);
    fixture.recover().await?;
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}

#[tokio::test]
async fn restart_waits_for_a_bitcoin_node_behind_the_checkpoint_or_proposal() -> anyhow::Result<()>
{
    let (fixture, source) = Fixture::late_proposal(3).await?;
    let canonical = source.lock().unwrap().canonical.clone();
    let metrics = crate::metrics::ViaVerifierBtcWatcherMetrics::default();
    let client = bitcoin_chain::regtest_client(&fixture.server.url("history"));
    let saved = fixture.position().await?;
    // At tip 1 the saved header is inactive. At tip 2 it is active but cannot confirm the proposal.
    for (tip, reason) in [(1, "Check node synchronization"), (2, "Bitcoin tip 2 is below 3")] {
        source.lock().unwrap().canonical.retain(|height, _| *height <= tip);
        metrics.report_tip(&client.check_history_checkpoint(saved).await);
        assert!(metrics.current_block_number.get().is_nan());
        assert_error(fixture.open(false).await, reason);
        assert!(!fixture.stopped().await?);
        assert_eq!(fixture.checkpoint().await?, 2);
        assert!(fixture.deposits().await?.is_empty());
        source.lock().unwrap().canonical = canonical.clone();
        metrics.report_tip(&client.check_history_checkpoint(saved).await);
        assert_eq!(metrics.current_block_number.get(), 3.0);
        assert_eq!(fixture.reopen_wallets().await?, fixture_wallets());
    }
    fixture.scan(&[3]).await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_confirmed_proposal_can_prove_displacement_even_after_switchback() -> anyhow::Result<()> {
    use serde_json::json;

    for in_child in [false, true] {
        let old = fixture_wallets();
        let (mut chain, genesis, proposal, approval) = bridge_proposal(&old);
        let saved = BitcoinBlock { height: 2, hash: chain.block(2, 0, vec![]) };
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[2]).await?;

        let proposal_id = json!(proposal.compute_txid());
        let (replacement, unread) = {
            let mut chain = source.lock().unwrap();
            let replacement = if in_child {
                chain.block(2, 1, vec![]);
                chain.block(3, 1, vec![proposal.clone()])
            } else {
                chain.block(2, 1, vec![proposal.clone()])
            };
            chain.canonical.insert(2, saved.hash);
            let unread = chain.block(3, 2, vec![proposal.clone()]);
            chain.block(3, 0, vec![approval, proposal]);
            (replacement, unread)
        };
        // Only the transaction lookup saw the other branch. Its header is now inactive.
        let server = BitcoinRpcServer::new(None, false, move |path, req| {
            let mut reply = source.lock().unwrap().answer(&req);
            if req["method"] == "getrawtransaction" && req["params"][0] == proposal_id {
                reply["blockhash"] = json!(if path == "/unread" { unread } else { replacement });
                if path != "/unknown" {
                    reply["confirmations"] = json!(u32::from(path != "/stale"));
                }
            }
            if path == "/corrupt"
                && req["method"] == "getblockheader"
                && req["params"][0] == json!(replacement)
            {
                reply["nonce"] = json!(0);
            }
            reply
        })?;
        for (path, reason) in [
            ("unknown", "not on the active chain"),
            ("stale", "not on the active chain"),
            ("corrupt", "Invalid Bitcoin header"),
            ("unread", "different branches"),
        ] {
            assert_retry(fixture.poll_at(&server.url(path)).await.context(path), reason);
            assert_eq!(fixture.checkpoint().await?, 2, "{path}");
            assert_eq!(fixture.reopen_wallets().await?, old, "{path}");
        }
        assert_replay_pending(fixture.poll_at(&server.url("confirmed")).await, saved);
        fixture.assert_stopped_at(2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_growing_tip_cannot_admit_a_replaced_proposal_during_the_first_walk() -> anyhow::Result<()>
{
    use via_btc_client::traits::BitcoinOps;

    let (fixture, source) = Fixture::late_proposal(5).await?;
    let saved = fixture.position().await?;
    let common = serde_json::json!(source.lock().unwrap().canonical[&3]);
    let server = BitcoinRpcServer::new(None, false, move |_, req| {
        let mut chain = source.lock().unwrap();
        if req["method"] == "getblockheader" && req["params"][0] == common {
            chain.block(5, 1, vec![]);
            chain.block(6, 1, vec![]);
        }
        chain.answer(&req)
    })?;
    let client = bitcoin_chain::regtest_client(&server.url("admission"));
    let error = client.verified_tip(saved).await.unwrap_err();
    assert_eq!(error.downcast::<ReplacedBlock>()?.0, saved.through());
    Ok(())
}

#[tokio::test]
async fn a_shorter_tip_during_the_saved_walk_pauses_admission_and_history() -> anyhow::Result<()> {
    use via_btc_client::traits::BitcoinOps;

    let (fixture, source) = Fixture::late_proposal(4).await?;
    let saved = fixture.position().await?;
    // The dependency at 4 is active when checked. Its parent then reports a tip of 3.
    let server = BitcoinRpcServer::new(None, false, move |_, req| {
        let mut chain = source.lock().unwrap();
        if req["method"] == "getblockheader"
            && req["params"][0] == serde_json::json!(chain.canonical[&3])
        {
            let last = chain.canonical.remove(&4).unwrap();
            let reply = chain.answer(&req);
            chain.canonical.insert(4, last);
            return reply;
        }
        chain.answer(&req)
    })?;
    let client = bitcoin_chain::regtest_client(&server.url("admission"));
    let reason = "Bitcoin tip 3 is below 4";
    assert_retry(client.verified_tip(saved).await, reason);
    assert_retry(fixture.poll_at(&server.url("reader")).await, reason);
    assert_eq!(fixture.checkpoint().await?, 2);
    assert!(fixture.deposits().await?.is_empty());
    assert_eq!(fixture.reopen_wallets().await?, fixture_wallets());
    fixture.scan(&[4]).await?;
    assert_eq!(fixture.deposits().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_unknown_header_stops_history_only_if_the_saved_height_changed() -> anyhow::Result<()> {
    let (fixture, source) = Fixture::late_proposal(4).await?;
    let original = source.lock().unwrap().canonical[&4];
    let rpc = source.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, req| {
        if req["method"] == "getblockheader" && req["params"][0] == original.to_string() {
            return serde_json::Value::Null;
        }
        rpc.lock().unwrap().answer(&req)
    })?;
    let scanner = reader(&fixture.pool, &server.url("missing-header"));
    let retry = scanner.loop_iteration(fixture.pool.connection().await?).await.unwrap_err();
    assert!(matches!(retry.downcast_ref(), Some(BitcoinError::Rpc(_))), "{retry:#}");
    assert!(!retry.is::<ReplacedBlock>(), "{retry:#}");
    fixture.open(false).await?;
    source.lock().unwrap().block(4, 10, vec![]);
    let lost = scanner.loop_iteration(fixture.pool.connection().await?).await;
    assert_replay_pending(lost, BitcoinBlock { height: 4, hash: original });
    source.lock().unwrap().canonical.insert(4, original);
    fixture.assert_stopped_at(2).await
}

#[tokio::test]
async fn restart_checks_the_later_proposal_even_if_the_approval_survives() -> anyhow::Result<()> {
    for displaced in [4, 3] {
        let (fixture, source) = Fixture::late_proposal(4).await?;
        let original = source.lock().unwrap().canonical[&displaced];
        // A branch switch can also make an intermediate parent stale during the walk.
        source.lock().unwrap().block(displaced, 9, vec![]);
        fixture.open(false).await?;
        assert!(fixture.stopped().await?);
        assert_eq!(fixture.checkpoint().await?, 2);
        source.lock().unwrap().canonical.insert(displaced, original);
        fixture.assert_stopped_at(2).await?;
        assert_eq!(fixture.wallets_after(4).await?, fixture_wallets());
    }
    Ok(())
}

#[tokio::test]
async fn a_changed_successor_stops_history_even_if_the_proposal_returns() -> anyhow::Result<()> {
    for (height, changed) in [(3, 3), (4, 3), (4, 4)] {
        let (fixture, source) = Fixture::late_proposal(height).await?;
        let saved = source.lock().unwrap().checkpoint(height).block;
        fixture.check_changed_successor(source, changed, saved, 2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_changed_ancestor_of_the_saved_block_stops_history() -> anyhow::Result<()> {
    let old = fixture_wallets();
    let (mut chain, genesis, approval) = mined_bridge_proposal(&old);
    chain.block(3, 0, vec![]);
    chain.block(4, 0, vec![]);
    let saved = chain.checkpoint(4).block;
    let (fixture, source) = Fixture::switchable(chain, genesis).await?;
    fixture.scan(&[4]).await?;
    source.lock().unwrap().block(5, 0, vec![approval, deposit(&old.bridge, 11)]);

    // A changed successor of the common proposal block contradicts the saved block's parent.
    fixture.check_changed_successor(source, 3, saved, 4).await?;
    assert_eq!(fixture.wallets_after(5).await?, old);
    Ok(())
}

#[tokio::test]
async fn a_second_approval_cannot_hide_a_replacement_of_saved_work() -> anyhow::Result<()> {
    use serde_json::json;

    let old = fixture_wallets();
    let next = taproot(5);
    // Block 3 contains a payment and approves a proposal from 2.
    // Only the first approval can make 3 saved evidence before that payment is scanned.
    for (saved, switch_after) in [(true, 3), (true, 2), (false, 3), (false, 2)] {
        let (mut chain, genesis, late, approve_late) = bridge_proposal(&old);
        let (ready, approve_ready) = chain.bridge_update(&old.governance, &next, &old.verifiers);
        let first = if saved {
            approve_late
        } else {
            chain.governance_update(&old.governance, &old.governance)
        };
        let payment = deposit(&old.bridge, 11);
        let previous = chain.block(2, 0, vec![first, ready]);
        let replacement = chain.block(3, 9, vec![]);
        let original = chain.block(3, 0, vec![late, approve_ready, payment.clone()]);
        let trigger = json!(chain.canonical[&switch_after]);
        let (fixture, source) = Fixture::switchable(chain, genesis).await?;
        fixture.scan(&[2]).await?;

        // Switch before the proposal header or after its body. The first switch lasts only one reply.
        let branch = source.clone();
        let server = BitcoinRpcServer::new(None, false, move |_, req| {
            let mut chain = branch.lock().unwrap();
            let reply = chain.answer(&req);
            if req["method"] == "getblock" && req["params"][0] == trigger {
                chain.canonical.insert(3, replacement);
            } else if req["method"] == "getblockheader" && req["params"][0] == json!(previous) {
                chain.canonical.insert(3, original);
            }
            reply
        })?;
        let result = fixture.poll_at(&server.url("reader")).await;
        source.lock().unwrap().canonical.insert(3, original);
        assert_eq!(fixture.wallets_after(3).await?, old);
        if saved {
            assert_replay_pending(result, BitcoinBlock { height: 3, hash: original });
            fixture.assert_stopped_at(2).await?;
        } else {
            let reason = if switch_after == 3 { "different branches" } else { "replaced by" };
            assert_retry(result, reason);
            assert_eq!(fixture.checkpoint().await?, 2);
            assert!(fixture.deposits().await?.is_empty());
            fixture.scan(&[3]).await?;
            assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
            assert_eq!(fixture.wallets_after(3).await?.bridge, next);
        }
    }
    Ok(())
}

#[tokio::test]
async fn only_a_switch_that_displaces_the_saved_proposal_stops_history() -> anyhow::Result<()> {
    for (first, tip) in [(3, 3), (3, 4), (4, 4)] {
        let (fixture, source) = Fixture::late_proposal(3).await?;
        if tip == 4 {
            source.lock().unwrap().block(4, 0, vec![]);
        }
        let original = source.lock().unwrap().canonical.clone();
        // Header 3 names the original 4. A switch at 4 alone displaces only unfinished work.
        let branch = source.clone();
        let server = BitcoinRpcServer::new(None, false, move |_, req| {
            let mut chain = branch.lock().unwrap();
            if req["method"] == "getblockhash" && req["params"][0] == tip {
                for n in first..=tip {
                    chain.block(n, 9, vec![]);
                }
            }
            chain.answer(&req)
        })?;
        let result = fixture.poll_at(&server.url("reader")).await;
        if first == 3 {
            assert_replay_pending(result, BitcoinBlock { height: 3, hash: original[&3] });
            source.lock().unwrap().canonical = original;
            fixture.assert_stopped_at(2).await?;
        } else {
            assert_retry(result, "different branches");
            assert_eq!(fixture.checkpoint().await?, 2);
            assert!(fixture.deposits().await?.is_empty());
            fixture.scan(&[4]).await?;
            assert_eq!(fixture.deposits().await?.len(), 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn competing_late_branches_cannot_justify_a_wallet_change() -> anyhow::Result<()> {
    use serde_json::{json, Value};

    let (mut chain, genesis, old) = bootstrapped_chain();
    let next = taproot(6);
    let (valid, approve) = chain.bridge_update(&old.governance, &next, &old.verifiers);
    let (first, early) = chain.bridge_update(&old.governance, &taproot(4), &old.verifiers);
    let (last, later) = chain.bridge_update(&old.governance, &taproot(5), &old.verifiers);
    // The highest dependency must survive even when a lower one is resolved last.
    let approval = chain.block(2, 0, vec![valid, approve, later, early]);
    let payment = deposit(&next, 1);
    chain.block(3, 0, vec![first, payment.clone()]);
    let middle = chain.block(4, 0, vec![]);
    let required = chain.block(5, 0, vec![last.clone()]);

    // Both branches contain the approval. Only one contains both later proposals.
    let mut fork = Chain::default();
    fork.canonical.insert(2, approval);
    fork.block(3, 1, vec![]);
    // The common parent is served by the original source. Only index this branch's suffix here.
    fork.canonical.remove(&2);
    let other_middle = fork.block(4, 1, vec![]);
    let other_last = fork.block(5, 1, vec![last.clone()]);
    let txid = last.compute_txid();
    fork.transactions.insert(txid.to_string(), last);
    let server = BitcoinRpcServer::new(None, false, move |path, req| {
        let id = &req["params"][0];
        if path == "/split"
            && (id == &json!(txid)
                || id == &json!(other_last)
                || id == &json!(other_middle)
                || id == &json!(5))
        {
            return fork.answer(&req);
        }
        let mut reply = chain.answer(&req);
        if path == "/gap" && req["method"] == "getblockheader" && id == &json!(middle) {
            reply["previousblockhash"] = Value::Null;
        }
        reply
    })?;
    let fixture = Fixture::start(server, genesis).await?;
    for (path, reason) in [("split", "different branches"), ("gap", "Missing Bitcoin parent")] {
        assert_retry(fixture.poll_at(&fixture.server.url(path)).await, reason);
        assert_eq!(fixture.checkpoint().await?, 1);
        assert_eq!(fixture.wallets_after(2).await?, old);
    }

    fixture.scan(&[2]).await?;
    assert_eq!(fixture.position().await?.through().hash, required);
    assert_eq!(fixture.reopen_wallets().await?.bridge, next);
    fixture.scan(&[5]).await?;
    let saved = fixture.position().await?;
    assert_eq!(saved.block.hash, required);
    assert_eq!(saved.required, None);
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}
