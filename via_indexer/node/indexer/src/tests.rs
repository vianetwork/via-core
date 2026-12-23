use std::{sync::Arc, time::Duration};

use bitcoin::{absolute::LockTime, secp256k1::Secp256k1, Address, Network, Transaction};
use serde_json::{json, Value};
use via_btc_client::{
    indexer::BitcoinInscriptionIndexer, inscriber::test_utils::MockBitcoinOps, traits::BitcoinOps,
};
use via_indexer_dal::{ConnectionPool, Indexer, IndexerDal};
use via_indexer_storage_init::ViaIndexerStorageInitializer;
use via_test_utils::{
    bitcoin_chain::{self, fixture_wallets, keypair, p2wpkh, Chain},
    bitcoin_rpc::BitcoinRpcServer,
};
use zksync_config::{configs::via_consensus::ViaGenesisConfig, ViaBtcWatchConfig};
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails};

use crate::L1Indexer;

pub(super) async fn block_stats() -> anyhow::Result<Value> {
    let mut stats = json!(MockBitcoinOps::default().get_block_stats(0).await?);
    // Bitcoin Core sends these five values as an array, while the RPC crate serializes a struct.
    stats["feerate_percentiles"] = json!([0, 0, 0, 0, 0]);
    Ok(stats)
}

async fn server(chain: Chain) -> anyhow::Result<BitcoinRpcServer> {
    let stats = block_stats().await?;
    BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |_, request| {
        if request["method"] == "getblockstats" {
            stats.clone()
        } else {
            chain.answer(&request)
        }
    })
}

pub(super) fn reader(pool: &ConnectionPool<Indexer>, url: &str) -> L1Indexer {
    let client = bitcoin_chain::regtest_client(url);
    let scanner = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(fixture_wallets()));
    L1Indexer::new(ViaBtcWatchConfig::for_tests(), scanner, client, pool.clone())
}

struct Fixture {
    genesis: ViaGenesisConfig,
    server: BitcoinRpcServer,
    pool: ConnectionPool<Indexer>,
}

impl Fixture {
    /// Bootstraps the indexer at block 1 with the fixture wallets, then lets `build` add blocks.
    async fn new(build: impl FnOnce(&mut Chain, &SystemWallets)) -> anyhow::Result<Self> {
        let mut chain = Chain::default();
        chain.block(1, 0, vec![]);
        let wallets = fixture_wallets();
        let genesis = chain.bootstrap(&wallets);
        build(&mut chain, &wallets);
        let server = server(chain).await?;
        let fixture = Self { genesis, server, pool: ConnectionPool::<Indexer>::test_pool().await };
        fixture.initializer(false).indexer_wallets().await?;
        Ok(fixture)
    }

    fn initializer(&self, restart_indexing: bool) -> ViaIndexerStorageInitializer {
        ViaIndexerStorageInitializer::new(
            self.pool.clone(),
            bitcoin_chain::regtest_client(&self.server.url("init")),
            self.genesis.clone(),
            L1Indexer::module_name(),
            restart_indexing,
        )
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

    async fn deposits(&self) -> anyhow::Result<Vec<String>> {
        let mut storage = self.pool.connection().await?;
        Ok(sqlx::query_scalar("SELECT encode(tx_id, 'hex') FROM deposits ORDER BY priority_id")
            .fetch_all(storage.conn())
            .await?)
    }

    /// Runs one iteration per entry of `checkpoints` and checks where each one stops.
    async fn scan(&self, checkpoints: &[u64]) -> anyhow::Result<()> {
        let mut reader = reader(&self.pool, &self.server.url("reader"));
        let mut storage = self.pool.connection().await?;
        for &checkpoint in checkpoints {
            reader.loop_iteration(&mut storage).await?;
            assert_eq!(self.checkpoint().await?, checkpoint);
        }
        Ok(())
    }

    async fn wallets_after(&self, block: i64) -> anyhow::Result<SystemWallets> {
        let raw =
            self.pool.connection().await?.via_wallet_dal().get_system_wallets_raw(block).await?;
        SystemWallets::try_from(raw.unwrap())
    }

    async fn checkpoint(&self) -> anyhow::Result<u64> {
        let mut storage = self.pool.connection().await?;
        let height: Option<i64> = sqlx::query_scalar(
            "SELECT last_indexer_l1_block FROM indexer_metadata WHERE module = $1",
        )
        .bind(L1Indexer::module_name())
        .fetch_optional(storage.conn())
        .await?;
        Ok(height.unwrap_or_default().try_into()?)
    }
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
    let payment = deposit(&fixture_wallets().bridge, 1);
    let fixture = Fixture::new(|chain, old| {
        let rotate = chain.governance_update(&old.governance, &governance);
        chain.block(2, 0, vec![rotate, payment.clone()]);
    })
    .await?;
    let mut reader = reader(&fixture.pool, &fixture.server.url("reader"));
    let mut storage = fixture.pool.connection().await?;
    // Fail at commit so the test observes rollback after every payment and wallet write.
    // Adapted from the main node's deferred trigger test (history uses indexer_metadata).
    // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/node/via_btc_watch/src/test/checkpoint.rs#L488-L507
    sqlx::raw_sql("CREATE FUNCTION reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_commit AFTER UPDATE ON indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_commit();")
        .execute(storage.conn())
        .await?;

    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("commit rejected"), "{error}");
    assert_eq!(fixture.checkpoint().await?, 1);
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    assert!(fixture.deposits().await?.is_empty());

    sqlx::raw_sql("DROP TRIGGER reject_commit ON indexer_metadata; DROP FUNCTION reject_commit();")
        .execute(storage.conn())
        .await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.wallets_after(2).await?.governance, governance);
    assert_eq!(fixture.deposits().await?, [payment.compute_txid().to_string()]);
    Ok(())
}

#[tokio::test]
async fn reused_bridge_proposal_rotates_again() -> anyhow::Result<()> {
    let bridge = taproot(3);
    let fixture = Fixture::new(|chain, old| {
        let (first, away) = chain.bridge_update(&old.governance, &bridge, &[p2wpkh(4), p2wpkh(5)]);
        let (second, back) =
            chain.bridge_update(&old.governance, &old.bridge, &[p2wpkh(6), p2wpkh(7)]);
        // Same proposal as `away`, approved by another transaction.
        let again = chain.approval(&old.governance, &away.output[1].script_pubkey.as_bytes()[2..]);
        chain.block(2, 0, vec![first, away]);
        chain.block(3, 0, vec![second, back]);
        chain.block(4, 0, vec![again]);
    })
    .await?;
    fixture.scan(&[2, 3, 4]).await?;

    assert_eq!(fixture.wallets_after(4).await?.bridge, bridge);
    Ok(())
}

#[tokio::test]
async fn same_block_rotation_and_restore_ends_on_restored_wallet() -> anyhow::Result<()> {
    let fixture = Fixture::new(|chain, old| {
        let away = chain.governance_update(&old.governance, &p2wpkh(2));
        let back = chain.governance_update(&old.governance, &old.governance);
        chain.block(2, 0, vec![away, back]);
    })
    .await?;
    fixture.scan(&[2]).await?;

    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    Ok(())
}

#[tokio::test]
async fn failed_reset_keeps_history_when_bootstrap_has_no_verifiers() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    let mut chain = Chain::default();
    chain.block(1, 0, vec![]);
    let genesis = chain.bootstrap(&SystemWallets { verifiers: vec![], ..fixture_wallets() });
    let reset = Fixture { genesis, server: server(chain).await?, pool: fixture.pool.clone() };

    let result = reset.initializer(true).indexer_wallets().await;
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.deposits().await?, [payment]);
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, fixture_wallets());
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains("No addresses for Verifier"), "{error:#}");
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
        ("TRUNCATE indexer_metadata, deposits, withdrawals", (0, 4, 0, 0)),
        ("TRUNCATE indexer_metadata, via_wallets, withdrawals", (0, 0, 1, 0)),
        ("TRUNCATE indexer_metadata, via_wallets, deposits", (0, 0, 0, 2)),
    ] {
        let fixture = Fixture::new(|chain, old| {
            let payment = crate::withdrawal_restart::payment(chain, &old.bridge, &[1, 1]);
            chain.block(2, 0, vec![deposit(&old.bridge, 1), payment]);
        })
        .await?;
        fixture.scan(&[2]).await?;
        let mut storage = fixture.pool.connection().await?;
        sqlx::raw_sql(damage).execute(storage.conn()).await?;

        let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
        assert!(format!("{error:#}").contains("Missing or zero history checkpoint"), "{error:#}");
        let rows: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM indexer_metadata), (SELECT count(*) FROM via_wallets),
                    (SELECT count(*) FROM deposits), (SELECT count(*) FROM withdrawals)",
        )
        .fetch_one(storage.conn())
        .await?;
        assert_eq!(rows, expected, "{damage}");
        assert_eq!(fixture.checkpoint().await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn writing_a_checkpoint_must_affect_one_row() -> anyhow::Result<()> {
    let fixture = Fixture::new(|_, _| {}).await?;
    let mut storage = fixture.pool.connection().await?;
    let mut metadata = storage.via_indexer_dal();
    let module = L1Indexer::module_name();
    assert!(metadata.init_indexer_metadata(module, 3).await.is_err());
    assert_eq!(fixture.checkpoint().await?, 1);
    metadata.delete_metadata().await?;
    assert!(metadata.update_last_processed_l1_block(module, 3).await.is_err());
    assert_eq!(fixture.checkpoint().await?, 0);
    Ok(())
}

#[tokio::test]
async fn invalid_checkpoints_cannot_wrap_to_a_known_wallet_height() -> anyhow::Result<()> {
    let (fixture, payment) = Fixture::with_deposit().await?;
    let mut storage = fixture.pool.connection().await?;
    let mut reader = reader(&fixture.pool, &fixture.server.url("reader"));
    for bad_height in [-1, i64::from(u32::MAX) + 2] {
        sqlx::query("UPDATE indexer_metadata SET last_indexer_l1_block = $1")
            .bind(bad_height)
            .execute(storage.conn())
            .await?;
        let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
        assert!(format!("{error:#}").contains("Invalid history checkpoint"), "{error:#}");
        assert!(reader.loop_iteration(&mut storage).await.is_err());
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
    let mut storage = fixture.pool.connection().await?;
    storage.via_indexer_dal().update_last_processed_l1_block(L1Indexer::module_name(), 2).await?;
    sqlx::query("UPDATE via_wallets SET l1_block_number = 0").execute(storage.conn()).await?;

    for checkpoint in [2, 0] {
        if checkpoint == 0 {
            storage.via_indexer_dal().delete_metadata().await?;
        }
        let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
        assert!(error.to_string().contains("Undated wallet in via_wallets"), "{error:#}");
        assert_eq!(fixture.checkpoint().await?, checkpoint);
        assert_eq!(fixture.wallets_after(0).await?.bridge, bridge);
        assert_eq!(fixture.deposits().await?, [deposit.compute_txid().to_string()]);
        let outputs: Vec<i64> = sqlx::query_scalar("SELECT vout FROM withdrawals ORDER BY vout")
            .fetch_all(storage.conn())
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
        .via_wallet_dal()
        .insert_wallets(&SystemWalletsDetails::try_from(legacy.clone())?, 0)
        .await?;

    let error = fixture.initializer(false).indexer_wallets().await.unwrap_err();
    assert!(error.to_string().contains("Undated wallet in via_wallets"), "{error:#}");
    assert_eq!(fixture.wallets_after(0).await?, legacy);
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.deposits().await?, [payment]);

    assert_eq!(fixture.initializer(true).indexer_wallets().await?, fixture_wallets());
    assert!(fixture
        .pool
        .connection()
        .await?
        .via_wallet_dal()
        .get_system_wallets_raw(0)
        .await?
        .is_none());
    assert_eq!(fixture.wallets_after(i64::MAX).await?, fixture_wallets());
    assert_eq!(fixture.initializer(false).indexer_wallets().await?, fixture_wallets());
    assert_eq!(fixture.checkpoint().await?, 1);
    assert!(fixture.deposits().await?.is_empty());
    Ok(())
}
