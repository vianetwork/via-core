use bitcoin::{hashes::Hash, BlockHash};
use via_btc_client::{
    inscriber::test_utils::{get_mock_inscriber_and_conditions, MockBitcoinOpsConfig},
    traits::Serializable,
    types::InscriptionMessage,
};
use via_verifier_dal::{Connection, ConnectionPool, Verifier, VerifierDal};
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
    let requests = storage.via_btc_sender_dal().list_new_inscription_request(10).await?;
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
    let requests = storage.via_btc_sender_dal().list_new_inscription_request(1).await?;
    let pending = &requests[0];
    let config = ViaBtcSenderConfig::for_tests();
    let mut source = MockBitcoinOpsConfig { block_height: 3, ..Default::default() };
    let inscriber = get_mock_inscriber_and_conditions(source.clone());
    let address = inscriber.inscriber_address()?;
    let mut manager =
        ViaBtcInscriptionManager::new(inscriber, pool.clone(), config.clone(), 1, None);
    let broadcasts = crate::metrics::METRICS.l1_transient_errors.get();
    let missing = manager.send_inscription_tx(&mut storage, pending).await.unwrap_err();
    assert!(format!("{missing:#}").contains("no checkpoint"), "{missing:#}");

    seed_reader(&mut storage, address).await?;
    // Recovery can commit after the sender reads the wallets but before it hands off the vote.
    let mut writer = pool.connection().await?;
    let mut owner = via_verifier_dal::via_indexer_dal::BTC_WATCH_OWNER.begin(&mut writer).await?;
    owner.via_l1_block_dal().insert_reorg_metadata(2, 0).await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(storage.conn()).await?;
    let (sent, committed) =
        tokio::join!(manager.send_inscription_tx(&mut storage, pending), async {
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
    let blocked = manager.send_inscription_tx(&mut storage, pending).await.unwrap_err();
    assert!(blocked.to_string().contains("recovery"), "{blocked:#}");
    assert!(storage
        .via_btc_sender_dal()
        .get_last_inscription_request_history(pending.id)
        .await?
        .is_none());

    storage.via_l1_block_dal().delete_l1_reorg(1).await?;
    let stale = manager.send_inscription_tx(&mut storage, pending).await.unwrap_err();
    assert!(format!("{stale:#}").contains("not caught up"), "{stale:#}");
    assert_eq!(crate::metrics::METRICS.l1_transient_errors.get(), broadcasts);
    assert!(storage
        .via_btc_sender_dal()
        .get_last_inscription_request_history(pending.id)
        .await?
        .is_none());
    let checkpoint = ScanCheckpoint::at(2, BlockHash::from_byte_array([2; 32]));
    storage
        .via_indexer_dal()
        .advance_checkpoint("via_btc_watch", checkpoint, &Default::default())
        .await?;
    manager.loop_iteration(&mut storage).await?;
    manager.loop_iteration(&mut storage).await?;
    let mut sender = storage.via_btc_sender_dal();
    let waiting = sender.get_last_inscription_request_history(pending.id).await?.unwrap();
    assert!(waiting.confirmed_at.is_none());
    assert_eq!(sender.get_inflight_inscriptions().await?.len(), 1);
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
            vec![],
            vec![],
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
    assert!(sender.get_inflight_inscriptions().await?.is_empty());
    let confirmed = sender.get_last_inscription_request_history(pending.id).await?.unwrap();
    assert_eq!(confirmed.id, waiting.id);
    assert!(confirmed.confirmed_at.is_some());
    assert_eq!(storage.via_block_dal().pending_inscriptions(11).await?, (0, Some(0), 0));
    Ok(())
}
