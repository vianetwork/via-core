use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use bitcoin::{
    absolute::LockTime, hashes::Hash, secp256k1::Secp256k1, Address, Network, Transaction, Txid,
};
use via_btc_client::{indexer::BitcoinInscriptionIndexer, types::FullInscriptionMessage};
use via_indexer_dal::{models::deposit::Deposit, Connection, ConnectionPool, Indexer, IndexerDal};
use via_indexer_storage_init::ViaIndexerStorageInitializer;
use via_test_utils::{
    bitcoin_chain::{self, fixture_wallets, keypair, p2wpkh, Chain},
    bitcoin_rpc::BitcoinRpcServer,
};
use zksync_config::ViaBtcWatchConfig;
use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails};

use crate::{message_processors::MessageProcessor, L1Indexer};

/// Keeps every message the payment processors receive and stores deposits through their storage.
#[derive(Debug, Default, Clone)]
struct Recorder(Arc<Mutex<Vec<FullInscriptionMessage>>>);

#[async_trait::async_trait]
impl MessageProcessor for Recorder {
    async fn process_messages(
        &mut self,
        storage: &mut Connection<'_, Indexer>,
        msgs: Vec<FullInscriptionMessage>,
        _: &mut BitcoinInscriptionIndexer,
    ) -> anyhow::Result<bool> {
        let deposits = msgs.iter().filter_map(|message| match message {
            FullInscriptionMessage::L1ToL2Message(deposit) => {
                Some(deposit_row(deposit.common.tx_id))
            }
            _ => None,
        });
        storage.via_transactions_dal().insert_deposit_many(deposits.collect()).await?;
        self.0.lock().unwrap().extend(msgs);
        Ok(false)
    }
}

/// Deposit ID in the byte order the deposit processor stores.
fn stored_id(txid: Txid) -> Vec<u8> {
    let mut id = txid.to_byte_array().to_vec();
    id.reverse();
    id
}

fn deposit_row(txid: Txid) -> Deposit {
    let tx_id = stored_id(txid);
    Deposit {
        priority_id: 0,
        canonical_tx_hash: tx_id.clone(),
        tx_id,
        block_number: 1,
        sender: String::new(),
        receiver: String::new(),
        value: 0,
        calldata: vec![],
        block_timestamp: 0,
    }
}

async fn deposit_stored(pool: &ConnectionPool<Indexer>, tx: &Transaction) -> anyhow::Result<bool> {
    let tx_id = stored_id(tx.compute_txid());
    Ok(pool.connection().await?.via_transactions_dal().deposit_exists(&tx_id).await?)
}

struct Fixture {
    chain: Arc<Mutex<Chain>>,
    server: BitcoinRpcServer,
    pool: ConnectionPool<Indexer>,
}

impl Fixture {
    /// Bootstraps the indexer at block 1 with the fixture wallets, then lets `build` add blocks.
    async fn new(build: impl FnOnce(&mut Chain, &SystemWallets)) -> anyhow::Result<Self> {
        let chain = Arc::new(Mutex::new(Chain::default()));
        let server = {
            let chain = chain.clone();
            BitcoinRpcServer::new(Some(Duration::from_secs(10)), true, move |_, request| {
                chain.lock().unwrap().answer(&request)
            })?
        };
        chain.lock().unwrap().block(1, 0, vec![]);
        let fixture = Self { chain, server, pool: ConnectionPool::<Indexer>::test_pool().await };
        fixture.initializer(false).indexer_wallets().await?;
        build(&mut fixture.chain.lock().unwrap(), &fixture_wallets());
        Ok(fixture)
    }

    fn initializer(&self, restart_indexing: bool) -> ViaIndexerStorageInitializer {
        let config = self.chain.lock().unwrap().bootstrap(&fixture_wallets());
        ViaIndexerStorageInitializer::new(
            self.pool.clone(),
            bitcoin_chain::regtest_client(&self.server.url("init")),
            config,
            L1Indexer::module_name(),
            restart_indexing,
        )
    }

    async fn reader(&self, recorder: &Recorder) -> anyhow::Result<L1Indexer> {
        let client = bitcoin_chain::regtest_client(&self.server.url("reader"));
        let scanner = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(fixture_wallets()));
        let mut reader =
            L1Indexer::new(ViaBtcWatchConfig::for_tests(), scanner, client, self.pool.clone())
                .await?;
        reader.message_processors = vec![Box::new(recorder.clone())];
        Ok(reader)
    }

    /// Runs one iteration per entry of `checkpoints` and checks where each one stops.
    async fn scan(&self, checkpoints: &[u64], recorder: &Recorder) -> anyhow::Result<()> {
        let mut reader = self.reader(recorder).await?;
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
        Ok(storage.via_indexer_dal().get_last_processed_l1_block(L1Indexer::module_name()).await?)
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
        let rotate_bridge = chain.bridge_update(&governance, &bridge, &verifiers);
        let stale_governance = chain.governance_update(&old.governance, &p2wpkh(9));
        chain.block(2, 0, vec![deposits[0].clone()]);
        chain.block(3, 0, vec![deposits[1].clone(), rotate_governance, deposits[2].clone()]);
        chain.block(4, 0, vec![rotate_bridge, stale_governance, deposits[3].clone()]);
        chain.block(5, 0, deposits[4..].to_vec());
    })
    .await?;
    let recorder = Recorder::default();
    fixture.scan(&[3, 4, 5], &recorder).await?;

    assert_eq!(
        fixture.wallets_after(3).await?,
        SystemWallets { governance: governance.clone(), ..old.clone() }
    );
    assert_eq!(
        fixture.wallets_after(5).await?,
        SystemWallets { bridge, verifiers, governance, ..old }
    );
    let recorded: Vec<_> = recorder
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|message| match message {
            FullInscriptionMessage::L1ToL2Message(deposit) => Some(deposit.common.tx_id),
            _ => None,
        })
        .collect();
    let expected: Vec<_> = [0, 1, 2, 3, 5].iter().map(|&i| deposits[i].compute_txid()).collect();
    assert_eq!(recorded, expected);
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
    let mut reader = fixture.reader(&Recorder::default()).await?;
    let mut storage = fixture.pool.connection().await?;
    // Adapted from main node failed-commit test, on indexer_metadata instead of via_indexer_metadata:
    // https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/node/via_btc_watch/src/test/checkpoint.rs#L488-L507
    sqlx::raw_sql("CREATE FUNCTION reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_commit AFTER UPDATE ON indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_commit();")
        .execute(storage.conn())
        .await?;

    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("commit rejected"), "{error}");
    assert_eq!(fixture.checkpoint().await?, 1);
    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    assert!(!deposit_stored(&fixture.pool, &payment).await?);

    sqlx::raw_sql("DROP TRIGGER reject_commit ON indexer_metadata; DROP FUNCTION reject_commit();")
        .execute(storage.conn())
        .await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.checkpoint().await?, 2);
    assert_eq!(fixture.wallets_after(2).await?.governance, governance);
    assert!(deposit_stored(&fixture.pool, &payment).await?);
    Ok(())
}

#[tokio::test]
async fn reused_bridge_proposal_rotates_again() -> anyhow::Result<()> {
    let bridge = taproot(3);
    let fixture = Fixture::new(|chain, old| {
        let away = chain.bridge_update(&old.governance, &bridge, &[p2wpkh(4), p2wpkh(5)]);
        let back = chain.bridge_update(&old.governance, &old.bridge, &[p2wpkh(6), p2wpkh(7)]);
        // Same proposal as `away`, approved by another transaction.
        let again = chain.approval(&old.governance, &away.output[1].script_pubkey.as_bytes()[2..]);
        chain.block(2, 0, vec![away]);
        chain.block(3, 0, vec![back]);
        chain.block(4, 0, vec![again]);
    })
    .await?;
    fixture.scan(&[2, 3, 4], &Recorder::default()).await?;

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
    fixture.scan(&[2], &Recorder::default()).await?;

    assert_eq!(fixture.wallets_after(2).await?, fixture_wallets());
    Ok(())
}

#[tokio::test]
async fn restart_replays_from_bootstrap_block_over_legacy_wallets() -> anyhow::Result<()> {
    let fixture = Fixture::new(|_, _| {}).await?;
    let legacy = SystemWallets { governance: p2wpkh(2), bridge: taproot(3), ..fixture_wallets() };
    let mut storage = fixture.pool.connection().await?;
    storage.via_wallet_dal().insert_wallets(&SystemWalletsDetails::try_from(legacy)?, 0).await?;
    storage.via_indexer_dal().update_last_processed_l1_block(L1Indexer::module_name(), 10).await?;
    let old_payment = deposit(&fixture_wallets().bridge, 1);
    storage
        .via_transactions_dal()
        .insert_deposit_many(vec![deposit_row(old_payment.compute_txid())])
        .await?;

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
    assert_eq!(fixture.checkpoint().await?, 1);
    assert!(!deposit_stored(&fixture.pool, &old_payment).await?);
    Ok(())
}
