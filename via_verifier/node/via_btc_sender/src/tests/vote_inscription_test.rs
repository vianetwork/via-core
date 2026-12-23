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

#[tokio::test]
async fn a_queued_vote_waits_for_the_reader_and_confirms_only_once() -> anyhow::Result<()> {
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    let (mut creator, _, _) = verified_vote(&pool, &mut storage).await?;
    creator.loop_iteration(&mut storage).await?;
    let requests = storage.via_btc_sender_dal().list_new_inscription_request(1).await?;
    let pending = &requests[0];
    let config = ViaBtcSenderConfig::for_tests();
    let mut source = MockBitcoinOpsConfig { block_height: 1, ..Default::default() };
    let inscriber = get_mock_inscriber_and_conditions(source.clone());
    let address = inscriber.inscriber_address()?;
    let mut manager =
        ViaBtcInscriptionManager::new(inscriber, pool.clone(), config.clone()).await?;
    let missing = manager.send_inscription_tx(&mut storage, pending).await.unwrap_err();
    assert!(format!("{missing:#}").contains("no checkpoint"), "{missing:#}");

    let wallets = SystemWallets {
        bridge: address.clone(),
        governance: address.clone(),
        sequencer: address.clone(),
        verifiers: vec![address],
    };
    let mut dal = storage.via_indexer_dal();
    dal.insert_wallets(&SystemWalletsDetails::try_from(wallets)?, 1).await?;
    dal.init_checkpoint(
        "via_btc_watch",
        ScanCheckpoint::at(1, BlockHash::from_byte_array([1; 32])),
    )
    .await?;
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
    manager.loop_iteration(&mut storage).await?;
    manager.loop_iteration(&mut storage).await?;
    let mut sender = storage.via_btc_sender_dal();
    let waiting = sender.get_last_inscription_request_history(pending.id).await?.unwrap();
    assert!(waiting.confirmed_at.is_none());
    assert_eq!(sender.get_inflight_inscriptions().await?.len(), 1);

    source.set_block_height(11);
    source.set_tx_confirmation(true);
    let inscriber = get_mock_inscriber_and_conditions(source);
    let mut manager = ViaBtcInscriptionManager::new(inscriber, pool, config).await?;
    manager.loop_iteration(&mut storage).await?;
    manager.loop_iteration(&mut storage).await?;
    let mut sender = storage.via_btc_sender_dal();
    assert!(sender.get_inflight_inscriptions().await?.is_empty());
    let confirmed = sender.get_last_inscription_request_history(pending.id).await?.unwrap();
    assert_eq!(confirmed.id, waiting.id);
    assert!(confirmed.confirmed_at.is_some());
    Ok(())
}
