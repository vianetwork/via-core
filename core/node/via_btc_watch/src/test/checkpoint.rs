use std::{
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

use bitcoin::{hashes::Hash, Address, BlockHash, Transaction, Txid};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;
use via_btc_client::{client::BitcoinClient, indexer::BitcoinInscriptionIndexer};
use via_test_utils::{bitcoin_chain, bitcoin_rpc::BitcoinRpcServer};
use zksync_config::ViaBtcWatchConfig;
use zksync_dal::{Connection, ConnectionPool, Core, CoreDal};
use zksync_types::{
    btc_block::BitcoinBlock,
    protocol_version::ProtocolSemanticVersion,
    via_wallet::{SystemWallets, SystemWalletsDetails},
    ProtocolVersion, ProtocolVersionId,
};

use crate::BtcWatch;

type FetchBarrier = (String, oneshot::Sender<()>, mpsc::Receiver<()>);

#[derive(Default)]
struct Chain {
    base: bitcoin_chain::Chain,
    requests: Vec<Value>,
    barrier: Option<FetchBarrier>,
}

struct FetchPause {
    entered: oneshot::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Drop for FetchPause {
    fn drop(&mut self) {
        let _ = self.release.send(());
    }
}

struct BitcoinFixture {
    chain: Arc<Mutex<Chain>>,
    server: BitcoinRpcServer,
    wallets: SystemWallets,
}

impl BitcoinFixture {
    fn new() -> anyhow::Result<Self> {
        let chain = Arc::new(Mutex::new(Chain::default()));
        let server = {
            let chain = chain.clone();
            BitcoinRpcServer::new(Some(Duration::from_secs(10)), true, move |actor, mut request| {
                request["actor"] = json!(actor);
                let (result, barrier) = {
                    let mut chain = chain.lock().unwrap();
                    chain.requests.push(request.clone());
                    let result = chain.base.answer(&request);
                    let barrier = if chain.barrier.as_ref().is_some_and(|(hash, _, _)| {
                        (matches!(request["method"].as_str(), Some("getblock" | "getrawtransaction"))
                            && request["params"][0] == *hash)
                            || (request["method"] == "getblockhash" && result == *hash)
                    }) {
                        chain.barrier.take()
                    } else {
                        None
                    };
                    (result, barrier)
                };
                if let Some((_, entered, release)) = barrier {
                    let _ = entered.send(());
                    release.recv_timeout(Duration::from_secs(45)).unwrap();
                }
                result
            })?
        };
        Ok(Self { chain, server, wallets: bitcoin_chain::fixture_wallets() })
    }

    fn client(&self, actor: &str) -> Arc<BitcoinClient> {
        bitcoin_chain::regtest_client(&self.server.url(actor))
    }

    fn block(&self, height: u32, fork: u32, txdata: Vec<Transaction>) -> BlockHash {
        self.chain.lock().unwrap().base.block(height, fork, txdata)
    }

    fn deposit(&self) -> Transaction {
        bitcoin_chain::deposit(&self.wallets.bridge)
    }

    fn upgrade(&self, version: ProtocolSemanticVersion) -> (Transaction, Transaction) {
        self.chain.lock().unwrap().base.protocol_upgrade(&self.wallets.governance, version)
    }

    fn governance_update(&self) -> (Transaction, Address) {
        let address = bitcoin_chain::p2wpkh(2);
        (
            self.chain.lock().unwrap().base.governance_update(&self.wallets.governance, &address),
            address,
        )
    }

    fn bootstrap_config(&self) -> zksync_config::configs::via_consensus::ViaGenesisConfig {
        self.chain.lock().unwrap().base.bootstrap(&self.wallets)
    }

    fn pause(&self, hash: impl ToString) -> FetchPause {
        let (entered, receiver) = oneshot::channel();
        let (release, blocked) = mpsc::channel();
        self.chain.lock().unwrap().barrier = Some((hash.to_string(), entered, blocked));
        FetchPause { entered: receiver, release }
    }

    async fn seed(&self, pool: &ConnectionPool<Core>) -> anyhow::Result<()> {
        let mut storage = pool.connection().await?;
        let saved = self.chain.lock().unwrap().base.checkpoint(1);
        storage.via_indexer_dal().init_checkpoint("via_btc_watch", saved).await?;
        storage
            .via_indexer_dal()
            .insert_wallets(&SystemWalletsDetails::try_from(self.wallets.clone())?, 1)
            .await?;
        let version = ProtocolVersion {
            version: ProtocolSemanticVersion {
                minor: ProtocolVersionId::Version27,
                ..ProtocolSemanticVersion::default()
            },
            ..ProtocolVersion::default()
        };
        storage.protocol_versions_dal().save_protocol_version_with_tx(&version).await?;
        storage.via_l1_block_dal().save_l1_blocks(&[saved.block]).await?;
        Ok(())
    }

    fn empty_blocks(tip: u32) -> anyhow::Result<Self> {
        let fixture = Self::new()?;
        for height in 1..=tip {
            fixture.block(height, 0, vec![]);
        }
        Ok(fixture)
    }

    async fn seeded_reader(
        &self,
        is_main_node: bool,
    ) -> anyhow::Result<(ConnectionPool<Core>, Connection<'static, Core>, BtcWatch)> {
        let pool = ConnectionPool::<Core>::test_pool().await;
        self.seed(&pool).await?;
        let reader = self.reader_for_role(pool.clone(), is_main_node).await?;
        Ok((pool.clone(), pool.connection().await?, reader))
    }

    async fn reader(&self, pool: ConnectionPool<Core>) -> anyhow::Result<BtcWatch> {
        self.reader_for_role(pool, true).await
    }

    async fn reader_for_role(
        &self,
        pool: ConnectionPool<Core>,
        is_main_node: bool,
    ) -> anyhow::Result<BtcWatch> {
        let client = self.client("reader");
        BtcWatch::new(
            ViaBtcWatchConfig::for_tests(),
            BitcoinInscriptionIndexer::new(client, Arc::new(self.wallets.clone())),
            pool,
            is_main_node,
        )
        .await
    }
}

async fn wait_until(pool: &ConnectionPool<Core>, query: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut storage = pool.connection().await?;
        while !sqlx::query_scalar::<_, bool>(query).fetch_one(storage.conn()).await? {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

async fn assert_deposit(
    storage: &mut Connection<'_, Core>,
    txid: Txid,
    expected_progress: u32,
) -> anyhow::Result<()> {
    let mut normalized = txid.to_byte_array();
    normalized.reverse();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT l1_block_number, l1_tx_mint::text FROM transactions WHERE signature=$1")
            .bind(normalized.as_slice())
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(rows, vec![(2, "500000000000000".into())]);
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, expected_progress);
    Ok(())
}

const OWNER_WAITER: &str = "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=1464095563::oid AND objid=0 AND objsubid=2 AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_during_the_scan_rolls_back_and_the_next_poll_credits_the_new_payment(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.block(1, 0, vec![]);
    let old = fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut reader = fixture.reader(pool.clone()).await?;
    let mut pause = fixture.pause(old);
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move {
        let result = reader.loop_iteration(&mut scan_pool.connection().await?).await;
        Ok::<_, anyhow::Error>((reader, result))
    });
    (&mut pause.entered).await?;
    let deposit = fixture.deposit();
    fixture.block(2, 100, vec![deposit.clone()]);
    fixture.block(3, 100, vec![]);
    drop(pause);
    let (mut reader, result) = scan.await??;
    assert!(result.unwrap_err().to_string().contains("Bitcoin parent changed"));
    let mut storage = pool.connection().await?;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, None);
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut storage, deposit.compute_txid(), 3).await
}

#[tokio::test]
async fn restart_refuses_reader_effects_ahead_of_the_saved_block() -> anyhow::Result<()> {
    for rotation in [false, true] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let effect = if rotation { fixture.governance_update().0 } else { fixture.deposit() };
        fixture.block(2, 0, vec![effect]);
        let (pool, mut storage, mut reader) = fixture.seeded_reader(!rotation).await?;
        let saved = storage.via_indexer_dal().watch_checkpoint().await?;
        reader.loop_iteration(&mut storage).await?;
        let complete = storage.via_indexer_dal().watch_checkpoint().await?;
        storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", saved, &Default::default())
            .await?;
        let err = via_node_storage_init::initialize_storage(
            pool.clone(),
            fixture.client("restart"),
            None,
            ViaBtcWatchConfig::for_tests(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("does not cover"), "{err:#}");
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
        storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", complete, &Default::default())
            .await?;
        via_node_storage_init::initialize_storage(
            pool,
            fixture.client("reconciled"),
            None,
            ViaBtcWatchConfig::for_tests(),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_stopped_reader_stays_stopped_after_a_restart() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(3)?;
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    reader.loop_iteration(&mut storage).await?;
    fixture.block(3, 1, vec![]);
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.is::<zksync_types::btc_block::ReplacedBlock>(), "{error:#}");

    // Bitcoin can return to the old block. Only an operator can tell what the other branch caused.
    fixture.block(3, 0, vec![]);
    let requests = fixture.chain.lock().unwrap().requests.len();
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    assert_eq!(crate::metrics::METRICS.stopped_at.get(), 3);
    let error = via_node_storage_init::initialize_storage(
        pool,
        fixture.client("restart"),
        None,
        ViaBtcWatchConfig::for_tests(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("stopped at replaced block 3"), "{error:#}");
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((3, 0)));
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);
    Ok(())
}

async fn send_proof(
    storage: &mut Connection<'_, Core>,
    proof: Txid,
    confirmed: bool,
) -> anyhow::Result<()> {
    use zksync_types::{
        block::L1BatchHeader, btc_inscription_operations::ViaBtcInscriptionRequestType as Request,
        L1BatchNumber,
    };

    let batch = L1BatchNumber(1);
    let header = L1BatchHeader::new(batch, 100, Default::default(), ProtocolVersionId::Version27);
    storage.blocks_dal().insert_mock_l1_batch(&header).await?;
    for kind in [Request::CommitL1BatchOnchain, Request::CommitProofOnchain] {
        let id = storage
            .btc_sender_dal()
            .via_save_btc_inscriptions_request(batch, kind.as_str().into(), vec![], 0)
            .await?;
        if matches!(kind, Request::CommitProofOnchain) {
            let history = storage
                .btc_sender_dal()
                .insert_inscription_request_history(&[1; 32], &proof[..], id, &[], &[], 0, 1)
                .await?;
            if confirmed {
                storage.btc_sender_dal().confirm_inscription(id, history).await?;
            }
        }
        storage.via_blocks_dal().insert_l1_batch_inscription_request_id(batch, id, kind).await?;
    }
    Ok(())
}

fn vote_fixture() -> anyhow::Result<(BitcoinFixture, Transaction)> {
    use zksync_types::H256;

    let fixture = BitcoinFixture::empty_blocks(1)?;
    let proof = bitcoin_chain::batch_proof(
        &mut fixture.chain.lock().unwrap().base,
        1,
        H256::repeat_byte(1),
        H256::zero(),
        2,
    );
    let txid = proof.compute_txid();
    fixture.block(2, 0, vec![bitcoin_chain::vote_for(txid), proof.clone()]);
    Ok((fixture, proof))
}

#[tokio::test]
async fn a_vote_counts_as_soon_as_its_proof_is_mined() -> anyhow::Result<()> {
    // The sender may record its own confirmation later. Waiting for it could lose the vote.
    for confirmed in [true, false] {
        for late in [true, false] {
            let (fixture, proof) = vote_fixture()?;
            let txid = proof.compute_txid();
            if late {
                fixture.block(2, 0, vec![bitcoin_chain::vote_for(txid)]);
                fixture.block(3, 0, vec![proof.clone()]);
            }
            fixture.chain.lock().unwrap().base.transactions.insert(txid.to_string(), proof);
            let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
            send_proof(&mut storage, txid, confirmed).await?;
            reader.loop_iteration(&mut storage).await?;
            let expected = if late { (0, 0, 0) } else { (0, 1, 1) };
            assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, expected);
            let last = u32::from(!late);
            assert_eq!(storage.via_blocks_dal().get_last_finalized_l1_batch().await?, last);
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_unavailable_proof_of_this_node_keeps_the_scan_uncommitted() -> anyhow::Result<()> {
    let (fixture, proof) = vote_fixture()?;
    let txid = proof.compute_txid();
    let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    send_proof(&mut storage, txid, true).await?;
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains(&format!("Locating proof {txid}")), "{error:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 0, 0));

    fixture.chain.lock().unwrap().base.transactions.insert(txid.to_string(), proof);
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
    assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 1, 1));
    Ok(())
}

#[tokio::test]
async fn unknown_or_invalid_vote_references_do_not_block_progress() -> anyhow::Result<()> {
    use zksync_types::H256;

    let mut chain = bitcoin_chain::Chain::default();
    let proof =
        bitcoin_chain::batch_proof(&mut chain, 2, H256::repeat_byte(2), H256::repeat_byte(1), 2);
    let batch = chain.transactions.values().next().unwrap();
    // Neither a batch in place of a proof nor a proof for batch 2 can authorize a vote for batch 1.
    for reference in [None, Some(batch), Some(&proof)] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let txid = reference.map_or_else(Txid::all_zeros, Transaction::compute_txid);
        let mut body: Vec<_> = reference.into_iter().cloned().collect();
        body.push(bitcoin_chain::vote_for(txid));
        fixture.block(2, 0, body);
        let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
        if let Some(transaction) = reference {
            send_proof(&mut storage, txid, true).await?;
            let mut store = fixture.chain.lock().unwrap();
            store.base.transactions.clone_from(&chain.transactions);
            store.base.transactions.insert(txid.to_string(), transaction.clone());
        }
        reader.loop_iteration(&mut storage).await?;
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
        assert_eq!(storage.via_votes_dal().get_vote_count(1).await?, (0, 0, 0));
        assert_eq!(storage.via_votes_dal().get_vote_count(2).await?, (0, 0, 0));
    }
    Ok(())
}

#[tokio::test]
async fn replay_skips_the_saved_deposit_and_queues_the_new_one() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let first = fixture.deposit();
    let mut second = fixture.deposit();
    second.input[0].previous_output.vout = 2;
    fixture.block(2, 0, vec![first.clone(), second.clone()]);
    let (_, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let parser = via_btc_client::indexer::MessageParser::new(bitcoin::Network::Regtest);
    let known = parser.parse_bridge_transaction(&first, 2, 0, &fixture.wallets);
    let known = [known.as_slice(), known.as_slice()].concat();
    assert_eq!(crate::message_processors::enqueue_deposits(&mut storage, &known).await?, 1);
    assert_eq!(crate::message_processors::enqueue_deposits(&mut storage, &known).await?, 0);
    reader.loop_iteration(&mut storage).await?;
    let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT priority_op_id, hash FROM transactions WHERE is_priority ORDER BY priority_op_id",
    )
    .fetch_all(storage.conn())
    .await?;
    assert_eq!(rows.len(), 2);
    for (index, tx) in [first, second].iter().enumerate() {
        assert_deposit(&mut storage, tx.compute_txid(), 2).await?;
        let messages = parser.parse_bridge_transaction(tx, 2, index, &fixture.wallets);
        let [via_btc_client::types::FullInscriptionMessage::L1ToL2Message(msg)] = &messages[..]
        else {
            anyhow::bail!("Expected one deposit");
        };
        let expected = zksync_types::l1::via_l1::ViaL1Deposit::try_from(msg)?.l1_tx().unwrap();
        assert_eq!(rows[index].0, expected.serial_id().0 as i64);
        assert_eq!(rows[index].1, expected.hash().as_bytes());
    }
    Ok(())
}

#[tokio::test]
async fn reapproval_restores_both_wallet_roles_under_the_new_approval() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let next = via_test_utils::utils::test_wallets();
    fixture.block(1, 0, vec![]);
    let approval = fixture.chain.lock().unwrap().base.reapprove_bridge(&fixture.wallets, &next);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut storage = pool.connection().await?;
    for (height, expected) in [(2, &next), (3, &fixture.wallets), (4, &next)] {
        let mut reader = fixture.reader(pool.clone()).await?;
        reader.loop_iteration(&mut storage).await?;
        let roles = storage.via_indexer_dal().get_system_wallets_raw(height).await?.unwrap();
        let actual = SystemWallets::try_from(roles)?;
        assert_eq!(actual.bridge, expected.bridge);
        assert_eq!(actual.verifiers, expected.verifiers);
    }
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT tx_hash FROM via_wallets WHERE l1_block_number = 4")
            .fetch_all(storage.conn())
            .await?;
    assert_eq!(ids, vec![approval.to_string(); 2]);
    Ok(())
}

async fn assert_uncredited_retry(
    db: &mut Connection<'_, Core>,
    error: anyhow::Error,
) -> anyhow::Result<()> {
    assert!(!error.is::<zksync_types::btc_block::ReplacedBlock>(), "{error:#}");
    assert_eq!(db.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert!(db.via_l1_block_dal().has_reorg_in_progress().await?.is_none());
    let count = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions WHERE is_priority")
        .fetch_one(db.conn())
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn losing_confirmation_depth_rolls_back_the_payment_until_catch_up() -> anyhow::Result<()> {
    for main in [true, false] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let payment = fixture.deposit();
        let paid = fixture.block(2, 0, vec![payment.clone()]);
        let tip = fixture.block(3, 0, vec![]);
        let (_, mut db, mut reader) = fixture.seeded_reader(main).await?;
        reader.indexer = BitcoinInscriptionIndexer::new(
            bitcoin_chain::regtest_client_with(&fixture.server.url("reader"), 1),
            Arc::new(fixture.wallets.clone()),
        );
        let mut pause = fixture.pause(paid);
        let (scan, shortened) = tokio::join!(reader.loop_iteration(&mut db), async {
            (&mut pause.entered).await?;
            fixture.chain.lock().unwrap().base.canonical.remove(&3);
            drop(pause);
            Ok::<_, anyhow::Error>(())
        });
        shortened?;
        assert_uncredited_retry(&mut db, scan.unwrap_err()).await?;
        fixture.chain.lock().unwrap().base.canonical.insert(3, tip);
        reader.loop_iteration(&mut db).await?;
        assert_deposit(&mut db, payment.compute_txid(), 2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_late_proposal_stays_required_until_the_reader_reaches_it() -> anyhow::Result<()> {
    for late in [3, 4] {
        let fixture = BitcoinFixture::empty_blocks(1)?;
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &fixture.wallets.governance,
            &via_test_utils::utils::test_wallets().bridge,
            &fixture.wallets.verifiers,
        );
        let deposit = fixture.deposit();
        fixture.block(2, 0, vec![approval, deposit.clone()]);
        fixture.block(3, 0, vec![]);
        let hash = fixture.block(late, 0, vec![proposal]);
        let (pool, mut db, _) = fixture.seeded_reader(true).await?;
        // The proposal is above the settled block, so only its hash protects the decision.
        let mut reader = fixture.reader(pool.clone()).await?;
        reader.indexer = BitcoinInscriptionIndexer::new(
            bitcoin_chain::regtest_client_with(&fixture.server.url("reader"), late - 2),
            Arc::new(fixture.wallets.clone()),
        );
        reader.loop_iteration(&mut db).await?;
        let saved = db.via_indexer_dal().watch_checkpoint().await?;
        assert_eq!(saved.required, Some(BitcoinBlock { height: late, hash }));
        assert_deposit(&mut db, deposit.compute_txid(), 2).await?;
        via_node_storage_init::initialize_storage(
            pool,
            fixture.client("restart"),
            None,
            ViaBtcWatchConfig::for_tests(),
        )
        .await?;
        fixture.block(late, 1, vec![]);
        let error = reader.loop_iteration(&mut db).await.unwrap_err();
        let lost = error.downcast::<zksync_types::btc_block::ReplacedBlock>()?.0;
        assert_eq!(Some(lost), saved.required);
    }
    Ok(())
}

#[tokio::test]
async fn both_node_roles_retry_approval_before_switching_deposits() -> anyhow::Result<()> {
    for is_main_node in [true, false] {
        let fixture = BitcoinFixture::new()?;
        let old = &fixture.wallets;
        let next = via_test_utils::utils::test_wallets().bridge;
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &old.governance,
            &next,
            &old.verifiers,
        );
        let id = proposal.compute_txid().to_string();
        let before = fixture.deposit();
        let mut after = bitcoin_chain::deposit(&next);
        after.lock_time = bitcoin::absolute::LockTime::from_consensus(3);
        let expected =
            [(2, before.compute_txid().to_string()), (3, after.compute_txid().to_string())];
        let mut stale = fixture.deposit();
        stale.lock_time = after.lock_time;
        fixture.block(1, 0, vec![]);
        fixture.block(
            2,
            0,
            vec![approval, bitcoin_chain::deposit(&next), before, proposal.clone()],
        );
        fixture.block(3, 0, vec![stale, after]);
        let pool = ConnectionPool::<Core>::test_pool().await;
        fixture.seed(&pool).await?;
        let mut reader = fixture.reader_for_role(pool.clone(), is_main_node).await?;
        let mut storage = pool.connection().await?;
        let mut observer = pool.connection().await?;
        fixture.chain.lock().unwrap().base.transactions.remove(&id);
        for (height, count, bridge) in [(1, 0, &old.bridge), (2, 1, &next), (3, 2, &next)] {
            let result = reader.loop_iteration(&mut storage).await;
            if height == 1 {
                assert!(result.unwrap_err().to_string().contains("Cannot verify bridge proposal"));
                fixture
                    .chain
                    .lock()
                    .unwrap()
                    .base
                    .transactions
                    .insert(id.clone(), proposal.clone());
            } else {
                result?;
            }
            assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, height);
            let rows = observer.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
            assert_eq!(&SystemWallets::try_from(rows)?.bridge, bridge);
            let deposits: Vec<(i32, String)> = sqlx::query_as(
                "SELECT l1_block_number, encode(signature,'hex') FROM transactions WHERE is_priority ORDER BY l1_block_number",
            ).fetch_all(observer.conn()).await?;
            assert_eq!(deposits, expected[..count]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_missed_fork_stops_both_roles_before_crediting_the_replacement_payment(
) -> anyhow::Result<()> {
    for main in [true, false] {
        let fixture = BitcoinFixture::new()?;
        let old = &fixture.wallets;
        let next = via_test_utils::utils::test_wallets();
        let (proposal, approval) = fixture.chain.lock().unwrap().base.bridge_update(
            &old.governance,
            &next.bridge,
            &next.verifiers,
        );
        fixture.block(1, 0, vec![]);
        let original = fixture.block(2, 0, vec![proposal.clone(), approval.clone()]);
        fixture.block(3, 0, vec![]);
        let (pool, mut storage, mut reader) = fixture.seeded_reader(main).await?;
        reader.loop_iteration(&mut storage).await?;
        let saved = storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?.unwrap();
        assert_eq!((saved.block.height, saved.block.hash), (2, original));
        let rows = storage.via_indexer_dal().get_system_wallets_raw(2).await?.unwrap();
        assert_eq!(SystemWallets::try_from(rows.clone())?.bridge, next.bridge);

        // Only the reader sees the switch. On the replacement branch the proposal is too late.
        fixture.block(2, 100, vec![approval]);
        fixture.block(
            3,
            100,
            vec![proposal, fixture.deposit(), bitcoin_chain::deposit(&next.bridge)],
        );
        let error = reader.loop_iteration(&mut storage).await.unwrap_err();
        assert!(error.to_string().contains("replaced"), "{error}");
        let mut restarted = fixture.reader_for_role(pool.clone(), main).await?;
        restarted.loop_iteration(&mut storage).await?;
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            via_node_storage_init::initialize_storage(
                pool.clone(),
                fixture.client("restart"),
                None,
                ViaBtcWatchConfig::for_tests(),
            ),
        )
        .await?
        .unwrap_err();
        assert!(error.to_string().contains("stopped at replaced block 2"), "{error:#}");
        assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 0)));
        assert_eq!(storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?, Some(saved));
        assert_eq!(storage.via_indexer_dal().get_system_wallets_raw(2).await?, Some(rows));
        let credits: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM transactions WHERE is_priority")
                .fetch_one(storage.conn())
                .await?;
        assert_eq!(credits, 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_block_that_was_read_replaces_an_old_unread_row() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (handover, next) = fixture.governance_update();
    let header = fixture.block(2, 0, vec![handover]);
    fixture.block(3, 0, vec![]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let unread = BitcoinBlock { height: 2, hash: BlockHash::all_zeros() };
    storage.via_l1_block_dal().save_l1_blocks(&[unread]).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_l1_block_dal().list_l1_blocks(2, 1).await?, [(2, header.to_string())]);
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
    fixture.reader(pool).await?.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    assert_eq!(storage.via_indexer_dal().wallets_at(3).await?.governance, next);
    Ok(())
}

#[tokio::test]
async fn retired_governance_cannot_hold_progress_with_an_unmined_proposal() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let (handover, next) = fixture.governance_update();
    let (_, stale) = fixture.chain.lock().unwrap().base.bridge_update(
        &fixture.wallets.governance,
        &bitcoin_chain::p2wpkh(3),
        &fixture.wallets.verifiers,
    );
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![handover]);
    fixture.block(3, 0, vec![stale]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    fixture.seed(&pool).await?;
    let mut storage = pool.connection().await?;
    for height in [2, 3] {
        fixture.reader(pool.clone()).await?.loop_iteration(&mut storage).await?;
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, height);
    }
    let saved = storage.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(
        SystemWallets::try_from(saved)?,
        SystemWallets { governance: next, ..fixture.wallets }
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_stop_commit_retries_the_observed_replacement_after_a_switch_back(
) -> anyhow::Result<()> {
    for startup in [false, true] {
        check_stop_retry(startup).await?;
    }
    Ok(())
}

async fn check_stop_retry(startup: bool) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let (pool, mut storage, reader) = fixture.seeded_reader(true).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    fixture.block(1, 1, vec![]);
    // The sequence exposes the attempted commit even though the trigger rolls it back.
    sqlx::raw_sql(
        "CREATE SEQUENCE stop_attempts;
         CREATE FUNCTION reject_first_stop() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('stop_attempts') = 1 THEN
                 PERFORM pg_advisory_xact_lock(761);
                 RAISE EXCEPTION 'first stop refused';
             END IF;
             RETURN NEW;
         END $$;
         CREATE CONSTRAINT TRIGGER reject_stop AFTER INSERT ON via_l1_reorg
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_first_stop()",
    )
    .execute(storage.conn())
    .await?;
    let mut barrier = storage.start_transaction().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(761)").execute(barrier.conn()).await?;
    let (stop, receiver) = watch::channel(false);
    let run = if startup {
        let client = fixture.client("startup");
        let pool = pool.clone();
        tokio::spawn(async move {
            let err = via_node_storage_init::initialize_storage(
                pool,
                client,
                None,
                ViaBtcWatchConfig::for_tests(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.downcast::<zksync_types::btc_block::ReplacedBlock>()?.0, saved.block);
            Ok(())
        })
    } else {
        tokio::spawn(reader.run(receiver))
    };
    wait_until(&pool, "SELECT is_called FROM stop_attempts").await?;
    assert_eq!(fixture.block(1, 0, vec![]), saved.block.hash);
    let requests = fixture.chain.lock().unwrap().requests.len();
    barrier.commit().await?;
    wait_until(&pool, "SELECT EXISTS(SELECT 1 FROM via_l1_reorg)").await?;
    if !startup {
        stop.send(true)?;
    }
    timeout(Duration::from_secs(5), run).await???;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), requests);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upgrade_waits_for_inclusion_and_a_late_proposal_needs_another_approval(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let first = ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into());
    let patch = ProtocolSemanticVersion::new(first.minor, 1.into());
    let (proposal, approval) = fixture.upgrade(patch);
    let gov = &fixture.wallets.governance;
    let boundary = fixture.chain.lock().unwrap().base.governance_update(gov, gov);
    fixture.block(2, 0, vec![fixture.deposit(), approval, boundary]);
    let (pool, mut storage, mut watcher) = fixture.seeded_reader(true).await?;
    let err = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(format!("{err:#}").contains("no block inclusion"), "{err:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions")
            .fetch_one(storage.conn())
            .await?,
        0
    );

    // The external node follows main-node versions and has no local upgrade decision to make.
    let (_external, mut replica, mut sync) = fixture.seeded_reader(false).await?;
    sync.loop_iteration(&mut replica).await?;
    assert_eq!(replica.via_indexer_dal().watch_checkpoint().await?.block.height, 2);

    let inclusion = fixture.block(3, 0, vec![proposal.clone()]);
    let mut restarted = fixture.reader_for_role(pool.clone(), true).await?;
    restarted.loop_iteration(&mut storage).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    assert_eq!(saved.block.height, 2);
    assert_eq!(saved.through().hash, inclusion);
    assert_eq!(storage.protocol_versions_dal().latest_semantic_version().await?, Some(first));
    restarted.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);

    let again = fixture.chain.lock().unwrap().base.approve_upgrade(gov, &proposal);
    fixture.block(4, 0, vec![again]);
    let error = restarted.loop_iteration(&mut storage).await.unwrap_err();
    assert!(format!("{error:#}").contains("patch upgrade"), "{error:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_approval_pauses_the_whole_scan_without_losing_the_registered_version(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::empty_blocks(1)?;
    let current = ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into());
    let patch = ProtocolSemanticVersion::new(current.minor, 1.into());
    let (proposal, approval) = fixture.upgrade(patch);
    fixture.block(2, 0, vec![fixture.deposit(), approval, proposal]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    for _ in 0..2 {
        let err = reader.loop_iteration(&mut storage).await.unwrap_err();
        assert!(format!("{err:#}").contains("patch upgrade"), "{err:#}");
        assert_eq!(storage.protocol_versions_dal().latest_semantic_version().await?, Some(current));
        assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transactions")
                .fetch_one(storage.conn())
                .await?,
            0
        );
        reader = fixture.reader_for_role(pool.clone(), true).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_commit_rolls_back_deposit_wallet_and_upgrade_then_same_reader_retries(
) -> anyhow::Result<()> {
    use crate::metrics::{InscriptionStage, METRICS};

    let gauge = &METRICS.inscriptions_processed[&InscriptionStage::Upgrade];
    let before = gauge.get();
    let fixture = BitcoinFixture::new()?;
    let deposit = fixture.deposit();
    let (proposal, upgrade) =
        fixture.upgrade(ProtocolSemanticVersion::new(ProtocolVersionId::Version28, 0.into()));
    let (wallet_update, new_governance) = fixture.governance_update();
    fixture.block(1, 0, vec![]);
    fixture.block(2, 0, vec![deposit.clone(), wallet_update, proposal, upgrade]);
    fixture.block(3, 0, vec![]);
    let (pool, mut storage, mut reader) = fixture.seeded_reader(true).await?;
    sqlx::raw_sql("CREATE FUNCTION reject_watch_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'watch commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_watch_commit AFTER UPDATE ON via_indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_watch_commit();")
        .execute(storage.conn()).await?;
    let error = reader.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("watch commit rejected"), "{error}");
    assert_eq!(gauge.get(), before);
    let mut observer = pool.connection().await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM transactions), (SELECT count(*) FROM via_wallets WHERE l1_block_number=2)",
    )
    .fetch_one(observer.conn())
    .await?;
    assert_eq!(counts, (0, 0));
    assert_eq!(
        observer.protocol_versions_dal().latest_semantic_version().await?.unwrap().minor,
        ProtocolVersionId::Version27
    );
    assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    sqlx::raw_sql("DROP TRIGGER reject_watch_commit ON via_indexer_metadata; DROP FUNCTION reject_watch_commit();")
        .execute(observer.conn())
        .await?;
    reader.loop_iteration(&mut storage).await?;
    assert_eq!(gauge.get(), 28);
    assert_deposit(&mut observer, deposit.compute_txid(), 2).await?;
    reader.loop_iteration(&mut storage).await?;
    assert_deposit(&mut observer, deposit.compute_txid(), 3).await?;
    assert_eq!(
        observer.protocol_versions_dal().latest_semantic_version().await?.unwrap().minor,
        ProtocolVersionId::Version28
    );
    let upgrade_hash: Option<Vec<u8>> = sqlx::query_scalar("SELECT upgrade_tx_hash FROM protocol_versions WHERE id=28")
        .fetch_one(observer.conn())
        .await?;
    let system_count: i64 = sqlx::query_scalar("SELECT count(*) FROM transactions WHERE hash=$1")
        .bind(upgrade_hash.unwrap())
        .fetch_one(observer.conn())
        .await?;
    assert_eq!(system_count, 1);
    let wallets = observer.via_indexer_dal().get_system_wallets_raw(3).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?.governance, new_governance);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initialization_seed_and_configured_restart_wait_for_owner() -> anyhow::Result<()> {
    use via_node_storage_init::initialize_storage;
    let fixture = BitcoinFixture::new()?;
    let bootstrap = fixture.bootstrap_config();
    let second = fixture.block(2, 0, vec![]);
    fixture.block(3, 0, vec![]);
    let pool = ConnectionPool::<Core>::test_pool().await;
    let mut storage = pool.connection().await?;
    assert!(storage.via_indexer_dal().lock_btc_watch().await.is_err());
    let mut owner = storage.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    let mut other = pool.connection().await?;
    let mut verifier = other.start_transaction().await?;
    for query in [
        "SELECT pg_try_advisory_xact_lock(1464095562::bigint)",
        "SELECT pg_try_advisory_xact_lock(1464095559::bigint)",
        "SELECT pg_try_advisory_xact_lock(1464095561,0)",
    ] {
        assert!(sqlx::query_scalar::<_, bool>(query).fetch_one(verifier.conn()).await?);
    }
    verifier.commit().await?;
    let init = tokio::spawn(initialize_storage(
        pool.clone(),
        fixture.client("initializer"),
        Some(bootstrap.clone()),
        ViaBtcWatchConfig::for_tests(),
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    assert_eq!(fixture.chain.lock().unwrap().requests.len(), 0);
    owner.rollback().await?;
    init.await??;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    let wallets = storage.via_indexer_dal().get_system_wallets_raw(1).await?.unwrap();
    assert_eq!(SystemWallets::try_from(wallets)?, fixture.wallets);
    let first_hash = fixture.chain.lock().unwrap().base.canonical[&1];
    assert_eq!(
        storage.via_l1_block_dal().list_l1_blocks(1, 1).await?,
        [(1, first_hash.to_string())]
    );
    let mut reader = fixture.reader_for_role(pool.clone(), false).await?;
    let mut pause = fixture.pause(second);
    let scan_pool = pool.clone();
    let scan = tokio::spawn(async move { reader.loop_iteration(&mut scan_pool.connection().await?).await });
    (&mut pause.entered).await?;
    let restart = tokio::spawn(initialize_storage(
        pool.clone(),
        fixture.client("initializer"),
        Some(bootstrap),
        ViaBtcWatchConfig { restart_indexing: true, ..ViaBtcWatchConfig::for_tests() },
    ));
    wait_until(&pool, OWNER_WAITER).await?;
    drop(pause);
    scan.await??;
    assert!(restart.await?.unwrap_err().to_string().contains("Cannot move Bitcoin checkpoint"));
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 3);
    Ok(())
}
