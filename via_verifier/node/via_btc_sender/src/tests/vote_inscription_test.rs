use std::sync::Arc;

use bitcoin::{hashes::Hash, Amount, BlockHash, OutPoint, TxOut, Txid};
use via_btc_client::{
    inscriber::test_utils::{
        get_mock_inscriber_and_conditions, MockBitcoinOpsConfig, MockBroadcasts,
    },
    traits::Serializable,
    types::InscriptionMessage,
};
use via_verifier_dal::{
    via_indexer_dal::BTC_WATCH_OWNER, Connection, ConnectionPool, Verifier, VerifierDal,
};
use zksync_config::ViaBtcSenderConfig;
use zksync_types::{
    btc_block::ScanCheckpoint,
    via_wallet::{SystemWallets, SystemWalletsDetails},
    H256,
};

use crate::{
    btc_inscription_manager::ViaBtcInscriptionManager, btc_vote_inscription::ViaVoteInscription,
};

async fn verified_vote(
    pool: &ConnectionPool<Verifier>,
    storage: &mut Connection<'_, Verifier>,
) -> anyhow::Result<(ViaVoteInscription, H256, i64)> {
    let tx_id = H256::random();
    storage
        .via_votes_dal()
        .insert_votable_transaction(
            1,
            H256::random(),
            H256::random(),
            "fixture".into(),
            tx_id,
            "proof".into(),
            "pubdata".into(),
            "batch".into(),
            None,
        )
        .await?;
    let mut creator =
        ViaVoteInscription::new(pool.clone(), ViaBtcSenderConfig::for_tests()).await?;
    assert!(creator.get_voting_operation(storage).await?.is_none());
    let id = storage.via_votes_dal().verify_votable_transaction(1, tx_id, true).await?;
    Ok((creator, tx_id, id))
}

#[tokio::test]
async fn only_a_verified_vote_is_queued() -> anyhow::Result<()> {
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    let (mut creator, tx_id, id) = verified_vote(&pool, &mut storage).await?;
    let (queued_id, vote, reference) = creator.get_voting_operation(&mut storage).await?.unwrap();
    assert_eq!(queued_id, id);
    assert!(vote);
    assert_eq!(H256::from_slice(&reference), tx_id);
    let inscription = creator.construct_voting_inscription_message(vote, reference)?;
    creator.loop_iteration(&mut storage).await?;
    let requests = storage.via_btc_sender_dal().pending_requests(10).await?;
    assert_eq!(requests.len(), 1);
    let bytes = requests[0].inscription_message.as_deref().unwrap();
    assert_eq!(InscriptionMessage::from_bytes(bytes), inscription);
    Ok(())
}

async fn seed_reader(
    storage: &mut Connection<'_, Verifier>,
    address: bitcoin::Address,
) -> anyhow::Result<(ScanCheckpoint, SystemWallets)> {
    let saved = ScanCheckpoint::at(1, BlockHash::from_byte_array([1; 32]));
    let wallets = SystemWallets {
        bridge: address.clone(),
        governance: address.clone(),
        sequencer: address.clone(),
        verifiers: vec![address],
    };
    let mut dal = storage.via_indexer_dal();
    dal.init_checkpoint("via_btc_watch", saved).await?;
    dal.insert_wallets(&SystemWalletsDetails::try_from(wallets.clone())?, 1).await?;
    Ok((saved, wallets))
}

struct VoteWallet {
    pool: ConnectionPool<Verifier>,
    network: Arc<MockBroadcasts>,
    source: MockBitcoinOpsConfig,
}

impl VoteWallet {
    async fn new(
        lost_replies: Vec<usize>,
    ) -> anyhow::Result<(Self, Connection<'static, Verifier>, ViaVoteInscription)> {
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut db = pool.connection().await?;
        let (creator, _, _) = verified_vote(&pool, &mut db).await?;
        let network = Arc::new(MockBroadcasts { lost_replies, ..Default::default() });
        let source = MockBitcoinOpsConfig {
            block_height: 2,
            broadcasts: Some(network.clone()),
            reveal_missing: true,
            ..Default::default()
        };
        seed_reader(&mut db, network.signer.address.clone()).await?;
        Ok((Self { pool, network, source }, db, creator))
    }

    async fn with_sent_vote() -> anyhow::Result<(Self, Connection<'static, Verifier>)> {
        let (wallet, mut db, mut creator) = Self::new(vec![]).await?;
        creator.loop_iteration(&mut db).await?;
        wallet.restart().loop_iteration(&mut db).await?;
        Ok((wallet, db))
    }

    fn restart(&self) -> ViaBtcInscriptionManager {
        ViaBtcInscriptionManager::new(
            get_mock_inscriber_and_conditions(self.source.clone()),
            self.pool.clone(),
            ViaBtcSenderConfig::for_tests(),
            1,
            None,
        )
    }
}

#[tokio::test]
async fn payment_progress_alone_blocks_new_and_saved_votes_even_if_the_tip_shrinks(
) -> anyhow::Result<()> {
    let (wallet, mut db, mut creator) = VoteWallet::new(vec![]).await?;
    let proof = db.via_indexer_dal().watch_checkpoint().await?;
    let payment = ScanCheckpoint::at(3, BlockHash::from_byte_array([3; 32]));
    assert!(proof.is_caught_up(wallet.source.block_height, 1));
    let mut split = BTC_WATCH_OWNER.begin(&mut db).await?;
    split.via_indexer_dal().advance_payments(payment, &Default::default()).await?;
    creator.loop_iteration(&mut split).await?;
    assert!(split.via_btc_sender_dal().next_inscription().await?.is_none());
    split.rollback().await?;

    creator.loop_iteration(&mut db).await?;
    let mut sender = wallet.restart();
    sender.loop_iteration(&mut db).await?;
    let pending = db.via_btc_sender_dal().next_inscription().await?.unwrap();
    assert!(pending.1.is_some());
    let mut split = BTC_WATCH_OWNER.begin(&mut db).await?;
    split.via_indexer_dal().advance_payments(payment, &Default::default()).await?;
    split.commit().await?;
    let blocked = sender.loop_iteration(&mut db).await.unwrap_err();
    assert!(blocked.to_string().contains("recovery"), "{blocked:#}");
    assert!(db.via_btc_sender_dal().next_inscription().await? == Some(pending));
    assert_eq!(wallet.network.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn vote_dispatch_follows_commit_and_retries_only_the_saved_bytes() -> anyhow::Result<()> {
    let (mut wallet, mut db, mut creator) = VoteWallet::new(vec![2]).await?;
    creator.loop_iteration(&mut db).await?;
    sqlx::raw_sql(
        "CREATE SEQUENCE vote_attempts;
         CREATE FUNCTION refuse_first_save() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('vote_attempts') = 1 THEN RAISE EXCEPTION 'save refused'; END IF;
             RETURN NEW;
         END $$;
         CREATE CONSTRAINT TRIGGER refuse_first_save AFTER INSERT ON via_btc_inscriptions_request_history
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_first_save()",
    )
    .execute(db.conn())
    .await?;
    let error = wallet.restart().loop_iteration(&mut db).await.unwrap_err();
    assert!(format!("{error:#}").contains("save refused"), "{error:#}");
    assert!(wallet.network.sent.lock().unwrap().is_empty());
    assert!(db.via_btc_sender_dal().next_inscription().await?.unwrap().1.is_none());

    let lost = wallet.restart().loop_iteration(&mut db).await.unwrap_err();
    assert!(format!("{lost:#}").contains("unacknowledged"), "{lost:#}");
    let (request, history) = db.via_btc_sender_dal().next_inscription().await?.unwrap();
    let saved = history.unwrap();
    wallet.source.fee_rate = 73;
    wallet.restart().loop_iteration(&mut db).await?;
    let active = db.via_btc_sender_dal().next_inscription().await?;
    assert!(active == Some((request, Some(saved))));
    let sent = wallet.network.sent.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[..2], sent[2..]);
    Ok(())
}

#[tokio::test]
async fn releasing_a_savepoint_cannot_authorize_publication() -> anyhow::Result<()> {
    let (wallet, mut db, mut creator) = VoteWallet::new(vec![]).await?;
    creator.loop_iteration(&mut db).await?;
    let mut outer = db.start_transaction().await?;
    let result = wallet.restart().loop_iteration(&mut outer).await;
    outer.rollback().await?;
    assert!(db.via_btc_sender_dal().next_inscription().await?.unwrap().1.is_none());
    assert!(wallet.network.sent.lock().unwrap().is_empty());
    assert!(result.unwrap_err().to_string().contains("outermost transaction"));
    Ok(())
}

#[tokio::test]
async fn an_unrelated_transaction_cannot_confirm_a_saved_vote() -> anyhow::Result<()> {
    let (mut wallet, mut db) = VoteWallet::with_sent_vote().await?;
    wallet.source.reveal_missing = false;
    wallet.source.set_tx_confirmation(true);
    sqlx::query("UPDATE via_btc_inscriptions_request_history SET reveal_tx_id = $1")
        .bind("01".repeat(32))
        .execute(db.conn())
        .await?;
    let result = wallet.restart().loop_iteration(&mut db).await;
    assert!(db.via_btc_sender_dal().next_inscription().await?.is_some());
    assert!(result.unwrap_err().to_string().contains("reveal ID differs"));
    assert_eq!(wallet.network.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn vote_retry_rechecks_the_message_and_current_wallet() -> anyhow::Result<()> {
    let (mut wallet, mut db) = VoteWallet::with_sent_vote().await?;
    let (_, saved) = db.via_btc_sender_dal().next_inscription().await?.unwrap();
    let saved = saved.unwrap();
    let mut reveal: bitcoin::Transaction = bincode::deserialize(&saved.signed_reveal_tx)?;
    reveal.input[1].witness.clear();
    assert_eq!(reveal.compute_txid(), saved.reveal_tx_id);
    let mut altered = db.start_transaction().await?;
    sqlx::query(
        "UPDATE via_btc_inscriptions_request_history SET signed_reveal_tx = $1 WHERE id = $2",
    )
    .bind(bincode::serialize(&reveal)?)
    .bind(saved.id)
    .execute(altered.conn())
    .await?;
    let error = wallet.restart().loop_iteration(&mut altered).await.unwrap_err();
    assert!(error.to_string().contains("Saved inscription differs"), "{error:#}");
    altered.rollback().await?;

    let mut rotated = db.via_indexer_dal().watch_wallets().await?;
    rotated.verifiers = vec![MockBroadcasts::default().signer.address];
    let next = ScanCheckpoint::at(2, BlockHash::from_byte_array([2; 32]));
    let mut tx = BTC_WATCH_OWNER.begin(&mut db).await?;
    tx.via_indexer_dal().advance_checkpoint("via_btc_watch", next, &rotated.try_into()?).await?;
    tx.commit().await?;
    wallet.source.set_block_height(3);
    let retired = wallet.restart().loop_iteration(&mut db).await.unwrap_err();
    assert!(retired.to_string().contains("Verifier address not found"), "{retired:#}");
    assert!(
        db.via_btc_sender_dal().saved_inscription(saved.inscription_request_id).await?
            == Some(saved)
    );
    assert_eq!(wallet.network.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_replaced_vote_keeps_its_inputs_but_allows_a_new_vote_with_free_funds(
) -> anyhow::Result<()> {
    let (mut wallet, mut db) = VoteWallet::with_sent_vote().await?;
    let (request, saved) = db.via_btc_sender_dal().next_inscription().await?.unwrap();
    let saved = saved.unwrap();
    let mut tx = BTC_WATCH_OWNER.begin(&mut db).await?;
    tx.via_indexer_dal().lock_withdrawal_invalidation().await?;
    tx.via_votes_dal().delete_votable_transactions(0).await?;
    tx.commit().await?;
    assert!(db.via_btc_sender_dal().next_inscription().await?.is_none());
    assert_eq!(db.via_block_dal().pending_inscriptions(3).await?, (0, Some(0), 0));
    let obsolete =
        wallet.restart().send_inscription_tx(&mut db, &request, Some(&saved)).await.unwrap_err();
    assert!(format!("{obsolete:#}").contains("changed before broadcast"), "{obsolete:#}");

    let (mut next, _, _) = verified_vote(&wallet.pool, &mut db).await?;
    next.loop_iteration(&mut db).await?;
    let output = TxOut {
        value: Amount::ONE_BTC,
        script_pubkey: wallet.network.signer.address.script_pubkey(),
    };
    let funding = wallet.network.sent.lock().unwrap()[0].input[0].previous_output;
    let change = OutPoint::new(saved.commit_tx_id, 0);
    wallet.source.set_utxos(vec![(funding, output.clone()), (change, output.clone())]);
    // Unrelated bytes would appear to release both the funding and the change.
    let mut other = wallet.network.sent.lock().unwrap()[0].clone();
    other.input[0].previous_output.vout += 1;
    let mut damaged = db.start_transaction().await?;
    sqlx::query(
        "UPDATE via_btc_inscriptions_request_history SET signed_commit_tx = $1 WHERE id = $2",
    )
    .bind(bincode::serialize(&other)?)
    .bind(saved.id)
    .execute(damaged.conn())
    .await?;
    let result = wallet.restart().loop_iteration(&mut damaged).await;
    damaged.rollback().await?;
    assert_eq!(wallet.network.sent.lock().unwrap().len(), 2);
    assert!(result.unwrap_err().to_string().contains("commit ID differs"));

    assert!(wallet.restart().loop_iteration(&mut db).await.is_err());
    assert_eq!(wallet.network.sent.lock().unwrap().len(), 2);
    let free = OutPoint::new(Txid::from_byte_array([3; 32]), 1);
    wallet.source.utxos.push((free, output));
    wallet.restart().loop_iteration(&mut db).await?;
    assert!(db.via_btc_sender_dal().saved_inscription(request.id).await? == Some(saved));
    let sent = wallet.network.sent.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert_ne!(sent[0].compute_txid(), sent[2].compute_txid());
    assert_eq!(sent[2].input.len(), 1);
    assert_eq!(sent[2].input[0].previous_output, free);
    Ok(())
}

#[tokio::test]
async fn refused_stop_commits_keep_the_original_replacement_until_it_is_saved() -> anyhow::Result<()>
{
    use std::time::Duration;

    use via_verifier_dal::via_indexer_dal::ViaIndexerDal;
    use zksync_types::btc_block::ReplacedBlock;

    let pool = ConnectionPool::<Verifier>::constrained_test_pool(1).await;
    let mut storage = pool.connection().await?;
    let address = get_mock_inscriber_and_conditions(Default::default()).inscriber_address()?;
    let (saved, wallets) = seed_reader(&mut storage, address).await?;
    // Sequence increments survive transaction rollback.
    sqlx::raw_sql(
        "CREATE SEQUENCE marker_attempts;
         CREATE FUNCTION refuse_twice() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('marker_attempts') <= 2 THEN RAISE EXCEPTION 'marker refused'; END IF;
             RETURN NEW;
         END $$;
         CREATE CONSTRAINT TRIGGER refuse_twice AFTER INSERT OR UPDATE ON via_l1_reorg
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.l1_block_number = 1)
         EXECUTE FUNCTION refuse_twice()",
    )
    .execute(storage.conn())
    .await?;
    let failed = storage
        .via_indexer_dal()
        .admit_inscription(saved, &wallets, 1, async { Err(saved.block.replaced()) })
        .await
        .unwrap_err();
    assert!(format!("{failed:#}").contains("marker refused"));
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, None);
    storage.via_l1_block_dal().insert_reorg_metadata(2, 0).await?;

    let period = Duration::from_millis(10);
    let interrupted =
        ViaIndexerDal::retry_displacement(&pool, failed, period, std::future::ready(()));
    let pending = tokio::time::timeout(Duration::from_secs(2), interrupted).await?.unwrap_err();
    assert_eq!(pending.downcast_ref::<ReplacedBlock>().unwrap().0, saved.block);
    drop(storage);
    let retry =
        ViaIndexerDal::retry_displacement(&pool, pending, period, std::future::pending::<()>());
    tokio::time::timeout(Duration::from_secs(5), retry).await??;
    let mut storage = pool.connection().await?;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((1, 0)));
    assert!(storage.via_indexer_dal().inscription_source().await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_queued_vote_waits_for_the_reader_and_confirms_only_once() -> anyhow::Result<()> {
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    let (mut creator, _, _) = verified_vote(&pool, &mut storage).await?;
    creator.loop_iteration(&mut storage).await?;
    let requests = storage.via_btc_sender_dal().pending_requests(1).await?;
    let pending = &requests[0];
    let config = ViaBtcSenderConfig::for_tests();
    let network = Arc::new(MockBroadcasts::default());
    let mut source = MockBitcoinOpsConfig {
        block_height: 3,
        broadcasts: Some(network.clone()),
        ..Default::default()
    };
    let inscriber = get_mock_inscriber_and_conditions(source.clone());
    let address = inscriber.inscriber_address()?;
    let mut manager =
        ViaBtcInscriptionManager::new(inscriber, pool.clone(), config.clone(), 1, None);
    let missing = manager.send_inscription_tx(&mut storage, pending, None).await.unwrap_err();
    assert!(format!("{missing:#}").contains("no checkpoint"), "{missing:#}");

    seed_reader(&mut storage, address).await?;
    // Recovery can commit after the sender reads the wallets but before it hands off the vote.
    let mut writer = pool.connection().await?;
    let mut owner = via_verifier_dal::via_indexer_dal::BTC_WATCH_OWNER.begin(&mut writer).await?;
    owner.via_l1_block_dal().insert_reorg_metadata(2, 0).await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(storage.conn()).await?;
    let (sent, committed) =
        tokio::join!(manager.send_inscription_tx(&mut storage, pending, None), async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                )
                .bind(pid)
                .fetch_one(owner.conn())
                .await?
                {
                    tokio::task::yield_now().await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            owner.commit().await?;
            Ok::<_, anyhow::Error>(())
        });
    committed?;
    let stale = sent.unwrap_err();
    assert!(stale.to_string().contains("changed before broadcast"), "{stale:#}");
    let blocked = manager.send_inscription_tx(&mut storage, pending, None).await.unwrap_err();
    assert!(blocked.to_string().contains("recovery"), "{blocked:#}");
    assert!(storage.via_btc_sender_dal().saved_inscription(pending.id).await?.is_none());

    storage.via_l1_block_dal().delete_l1_reorg(1).await?;
    let stale = manager.send_inscription_tx(&mut storage, pending, None).await.unwrap_err();
    assert!(format!("{stale:#}").contains("not caught up"), "{stale:#}");
    assert!(network.sent.lock().unwrap().is_empty());
    assert!(storage.via_btc_sender_dal().saved_inscription(pending.id).await?.is_none());
    let checkpoint = ScanCheckpoint::at(2, BlockHash::from_byte_array([2; 32]));
    storage
        .via_indexer_dal()
        .advance_checkpoint("via_btc_watch", checkpoint, &Default::default())
        .await?;
    manager.loop_iteration(&mut storage).await?;
    manager.loop_iteration(&mut storage).await?;
    let mut sender = storage.via_btc_sender_dal();
    let waiting = sender.saved_inscription(pending.id).await?.unwrap();
    assert!(waiting.confirmed_at.is_none());
    assert_eq!(sender.next_inscription().await?.unwrap().0.id, pending.id);
    let height = waiting.sent_at_block;
    assert_eq!(storage.via_block_dal().pending_inscriptions(height - 1).await?, (1, Some(0), 0));
    assert_eq!(storage.via_block_dal().pending_inscriptions(height).await?, (1, Some(1), 0));
    let mut retry = storage.start_transaction().await?;
    retry
        .via_btc_sender_dal()
        .insert_inscription_request_history(
            "05".repeat(32),
            "06".repeat(32),
            pending.id,
            &[],
            &[],
            1,
            height + 1,
        )
        .await?;
    assert_eq!(retry.via_block_dal().pending_inscriptions(height).await?, (1, Some(0), 0));
    retry.rollback().await?;

    source.set_block_height(11);
    source.set_tx_confirmation(true);
    let inscriber = get_mock_inscriber_and_conditions(source);
    let mut manager = ViaBtcInscriptionManager::new(inscriber, pool, config, 1, None);
    manager.loop_iteration(&mut storage).await?;
    manager.loop_iteration(&mut storage).await?;
    let mut sender = storage.via_btc_sender_dal();
    assert!(sender.next_inscription().await?.is_none());
    let confirmed = sender.saved_inscription(pending.id).await?.unwrap();
    assert_eq!(confirmed.id, waiting.id);
    assert!(confirmed.confirmed_at.is_some());
    assert_eq!(storage.via_block_dal().pending_inscriptions(11).await?, (0, Some(0), 0));
    Ok(())
}

#[tokio::test]
async fn replacement_during_commit_withholds_the_reveal() -> anyhow::Result<()> {
    use std::time::Duration;
    use tokio::sync::Barrier;

    for replace in [true, false] {
        let (mut wallet, mut db, mut creator) = VoteWallet::new(vec![]).await?;
        creator.loop_iteration(&mut db).await?;
        let gate = Arc::new(Barrier::new(2));
        wallet.source.reply_gate = Some(gate.clone());
        let mut sender = wallet.restart();
        let mut reader = wallet.pool.connection().await?;

        let inspect = async {
            // The signed pair is durable, and the reader can replace a proof during the commit RPC.
            gate.wait().await;
            let mut tx = BTC_WATCH_OWNER.begin(&mut reader).await?;
            let (request, history) = tx.via_btc_sender_dal().next_inscription().await?.unwrap();
            let saved = history.unwrap();
            if replace {
                tx.via_indexer_dal().lock_withdrawal_invalidation().await?;
                tx.via_votes_dal().delete_votable_transactions(0).await?;
            }
            tx.commit().await?;
            gate.wait().await;
            if !replace {
                // A reader cannot invalidate this vote during the reveal RPC.
                gate.wait().await;
                let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
                    .bind(via_verifier_dal::BTC_WATCH_OWNER_LOCK_KEY)
                    .fetch_one(reader.conn())
                    .await?;
                assert!(!available);
                gate.wait().await;
            }
            anyhow::Ok((request.id, saved))
        };
        let (sent, inspected) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(sender.loop_iteration(&mut db), inspect)
        })
        .await?;
        let (request, saved) = inspected?;
        if replace {
            assert!(sent.unwrap_err().to_string().contains("changed before reveal"));
        } else {
            sent?;
        }
        assert_eq!(wallet.network.sent.lock().unwrap().len(), if replace { 1 } else { 2 });
        assert_eq!(db.via_btc_sender_dal().next_inscription().await?.is_none(), replace);
        assert!(db.via_btc_sender_dal().saved_inscription(request).await? == Some(saved));
    }
    Ok(())
}
