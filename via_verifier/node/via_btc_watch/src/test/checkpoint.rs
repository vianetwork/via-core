use std::sync::atomic::AtomicBool;

use bitcoin::{absolute, hashes::Hash, transaction, Transaction, TxIn};
use via_verifier_block_reverter::ViaVerifierBlockReverter;
use via_verifier_dal::{via_indexer_dal::BTC_WATCH_OWNER, BTC_WATCH_OWNER_LOCK_KEY};
use zksync_config::configs::via_reorg_detector::ViaReorgDetectorConfig;

use super::*;
use crate::{message_processors::MessageProcessorError, metrics::METRICS};

#[tokio::test]
async fn replacing_a_late_upgrade_proposal_invalidates_the_saved_skip() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let version = via_verifier_types::protocol_version::get_sequencer_version();
    let governance = &fixture.wallets.governance;
    let inclusion = {
        let mut chain = fixture.chain.lock().unwrap();
        let (proposal, approval) = chain.protocol_upgrade(governance, version);
        let boundary = chain.governance_update(governance, governance);
        chain.block(2, 0, vec![approval, boundary]);
        chain.block(3, 0, vec![proposal])
    };
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    fixture.watcher(pool.clone())?.loop_iteration(&mut storage).await?;
    let saved = ScanCheckpoint {
        required: Some(zksync_types::btc_block::BitcoinBlock { height: 3, hash: inclusion }),
        ..fixture.chain.lock().unwrap().checkpoint(2)
    };
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    assert!(storage.via_protocol_versions_dal().latest_semantic_version().await?.is_none());
    fixture.chain.lock().unwrap().block(3, 1, vec![]);
    let mut restarted = fixture.watcher(pool)?;
    restarted.loop_iteration(&mut storage).await.unwrap_err();
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((3, 0)));
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    Ok(())
}

#[tokio::test]
async fn upgrade_approval_preserves_the_executed_version_through_restart() -> anyhow::Result<()> {
    use zksync_types::{protocol_version::ProtocolSemanticVersion, ProtocolVersionId};
    let supported = via_verifier_types::protocol_version::get_sequencer_version();
    let previous = ProtocolSemanticVersion::new(ProtocolVersionId::Version27, 0.into());
    let patch = ProtocolSemanticVersion::new(supported.minor, 1.into());
    for (current, next) in [(supported, patch), (supported, supported), (previous, supported)] {
        let fixture = BitcoinFixture::new()?;
        {
            let mut chain = fixture.chain.lock().unwrap();
            let (proposal, approval) = chain.protocol_upgrade(&fixture.wallets.governance, next);
            chain.block(2, 0, vec![approval, proposal]);
        }
        let (pool, mut storage) = fixture.seeded_store(1).await?;
        let original = H256::repeat_byte(8);
        let mut versions = storage.via_protocol_versions_dal();
        versions
            .save_protocol_version(current, &[2; 32], &[3; 32], original.as_bytes(), &[4; 32])
            .await?;
        versions.mark_upgrade_as_executed(original, 1).await?;
        let gauge = &METRICS.inscriptions_processed[&crate::metrics::InscriptionStage::Upgrade];
        if current == previous {
            let before = gauge.get();
            sqlx::raw_sql("CREATE FUNCTION reject_upgrade() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'upgrade commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_upgrade AFTER UPDATE ON via_indexer_metadata DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_upgrade();")
                .execute(storage.conn()).await?;
            let error =
                fixture.watcher(pool.clone())?.loop_iteration(&mut storage).await.unwrap_err();
            assert!(error.to_string().contains("upgrade commit rejected"), "{error}");
            assert_eq!(gauge.get(), before);
            sqlx::raw_sql("DROP TRIGGER reject_upgrade ON via_indexer_metadata; DROP FUNCTION reject_upgrade();")
                .execute(storage.conn()).await?;
        }
        for _ in 0..2 {
            let mut watcher = fixture.watcher(pool.clone())?;
            let result = watcher.loop_iteration(&mut storage).await;
            if next == patch {
                let err = result.unwrap_err();
                assert!(err.to_string().contains("patch upgrade"), "{err}");
            } else {
                result?;
            }
            let saved = storage.via_indexer_dal().watch_checkpoint().await?;
            if current == previous {
                assert_eq!(gauge.get(), next.minor as usize);
            }
            assert_eq!(saved.block.height, if next == patch { 1 } else { 2 });
            let mut versions = storage.via_protocol_versions_dal();
            assert_eq!(versions.latest_protocol_semantic_version().await?, Some(current));
            assert_eq!(versions.get_protocol_upgrade_tx(current.minor).await?, Some(original));
            assert_eq!(
                versions.get_in_progress_upgrade_tx_hash().await?.is_some(),
                current == previous
            );
        }
    }
    Ok(())
}

async fn pending_first_proof(
) -> anyhow::Result<(BitcoinFixture, ConnectionPool<Verifier>, Connection<'static, Verifier>)> {
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    fixture.add_block(3, None);
    let (pool, storage) = fixture.seeded_store(1).await?;
    Ok((fixture, pool, storage))
}

fn spawn_scan(
    mut watcher: VerifierBtcWatch,
    pool: ConnectionPool<Verifier>,
) -> tokio::task::JoinHandle<Result<(), MessageProcessorError>> {
    tokio::spawn(async move {
        let mut storage = pool.connection().await?;
        watcher.loop_iteration(&mut storage).await
    })
}

async fn assert_progress(
    storage: &mut Connection<'_, Verifier>,
    height: u32,
    batch: Option<(u32, u8)>,
) -> anyhow::Result<()> {
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, height);
    let last = storage.via_votes_dal().get_last_batch_in_canonical_chain().await?;
    assert_eq!(last, batch.map(|(number, hash)| (number, vec![hash; 32])));
    Ok(())
}

#[tokio::test]
async fn unavailable_vote_batch_retries_without_losing_the_proof() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let proof =
        batch_proof(&mut fixture.chain.lock().unwrap(), 1, H256::repeat_byte(1), H256::zero(), 2);
    let txid = proof.compute_txid();
    fixture.chain.lock().unwrap().block(2, 0, vec![proof.clone()]);
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool)?;
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 2, Some((1, 1))).await?;
    let id = storage
        .via_votes_dal()
        .get_votable_transaction_id(
            via_verifier_types::utils::convert_txid_to_h256(txid).as_bytes(),
        )
        .await?
        .unwrap();
    let batch = {
        let mut chain = fixture.chain.lock().unwrap();
        let batch = std::mem::take(&mut chain.transactions);
        chain.transactions.insert(txid.to_string(), proof);
        chain.block(3, 0, vec![bitcoin_chain::vote_for(txid)]);
        batch
    };
    fixture.sync_headers(&mut storage).await?;
    let error = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("Reading batch"), "{error:#}");
    assert_progress(&mut storage, 2, Some((1, 1))).await?;
    assert_eq!(storage.via_votes_dal().get_vote_count(id).await?, (0, 0, 0));

    fixture.chain.lock().unwrap().transactions.extend(batch);
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 3, Some((1, 1))).await?;
    assert_eq!(storage.via_votes_dal().get_vote_count(id).await?, (0, 1, 1));
    Ok(())
}

#[tokio::test]
async fn unknown_vote_does_not_block_the_verifier() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let vote = bitcoin_chain::vote_for(bitcoin::Txid::all_zeros());
    fixture.chain.lock().unwrap().block(2, 0, vec![vote]);
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    fixture.watcher(pool)?.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 2, None).await
}

#[tokio::test]
async fn a_vote_counts_in_either_order_within_one_block() -> anyhow::Result<()> {
    // One scan reads all blocks, and a vote mined in an earlier block than its proof must not count.
    for (proof_first, split) in [(false, false), (true, false), (false, true)] {
        let fixture = BitcoinFixture::new()?;
        let txid = {
            let mut chain = fixture.chain.lock().unwrap();
            let proof = batch_proof(&mut chain, 1, H256::repeat_byte(1), H256::zero(), 2);
            let txid = proof.compute_txid();
            chain.transactions.insert(txid.to_string(), proof.clone());
            let vote = bitcoin_chain::vote_for(txid);
            let messages = if proof_first { vec![proof, vote] } else { vec![vote, proof] };
            if split {
                for (height, tx) in (2..).zip(messages) {
                    chain.block(height, 0, vec![tx]);
                }
            } else {
                chain.block(2, 0, messages);
                chain.block(3, 0, vec![]);
            }
            txid
        };
        let (pool, mut storage) = fixture.seeded_store(1).await?;
        // A restart after the next empty block must keep the single vote.
        for height in [3, 4] {
            if height == 4 {
                fixture.add_block(4, None);
                fixture.sync_headers(&mut storage).await?;
            }
            fixture.watcher(pool.clone())?.loop_iteration(&mut storage).await?;
            assert_progress(&mut storage, height, Some((1, 1))).await?;
            let mut votes = storage.via_votes_dal();
            let proof = via_verifier_types::utils::convert_txid_to_h256(txid);
            let id = votes.get_votable_transaction_id(proof.as_bytes()).await?.unwrap();
            let expected = i64::from(!split);
            assert_eq!(votes.get_vote_count(id).await?, (0, expected, expected));
        }
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_bridge_proposal_rolls_back_governance_and_retries_without_restart(
) -> anyhow::Result<()> {
    let mut wallets = bitcoin_chain::fixture_wallets();
    let mut chain = bitcoin_chain::Chain::default();
    chain.block(1, 0, vec![]);
    let saved = chain.checkpoint(1);
    let next = bitcoin_chain::p2wpkh(2);
    let bridge = via_test_utils::utils::test_wallets().bridge;
    let governance = chain.governance_update(&wallets.governance, &next);
    let (proposal, approval) =
        chain.bridge_update(&wallets.governance, &bridge, &wallets.verifiers);
    let hash = chain.block(2, 0, vec![governance, approval, proposal]);
    let following = chain.block(3, 0, vec![]);
    let available = Arc::new(AtomicBool::new(false));
    let serve = available.clone();
    let server = BitcoinRpcServer::new(Some(Duration::from_secs(10)), false, move |_, req| {
        let mut reply = chain.answer(&req);
        if req["method"] == "getrawtransaction"
            && req["params"][1] == true
            && !serve.load(Ordering::SeqCst)
        {
            reply["blockhash"] = serde_json::Value::Null;
        }
        reply
    })?;
    let pool = ConnectionPool::<Verifier>::test_pool().await;
    let mut storage = pool.connection().await?;
    seed_wallets(&mut storage, &wallets, saved).await?;
    storage.via_l1_block_dal().insert_l1_block(2, hash.to_string()).await?;
    storage.via_l1_block_dal().insert_l1_block(3, following.to_string()).await?;
    let client = bitcoin_chain::regtest_client(&server.url("verifier"));
    let indexer = BitcoinInscriptionIndexer::new(client, Arc::new(wallets.clone()));
    let mut watcher = VerifierBtcWatch::new(ViaBtcWatchConfig::for_tests(), indexer, pool.clone())?;
    let mut observer = pool.connection().await?;
    for (ready, checkpoint) in [(false, 1), (true, 2)] {
        available.store(ready, Ordering::SeqCst);
        let result = watcher.loop_iteration(&mut storage).await;
        if ready {
            result?;
            wallets.governance = next.clone();
            wallets.bridge = bridge.clone();
        } else {
            assert!(matches!(result, Err(MessageProcessorError::Internal(_))));
        }
        assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, checkpoint);
        let rows = observer.via_indexer_dal().get_system_wallets_raw(2).await?.unwrap();
        assert_eq!(SystemWallets::try_from(rows)?, wallets);
    }

    // Accepting a proposal cannot release the old withdrawal wallet's holds.
    let error = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("withdrawal wallet changed"), "{error}");
    assert_eq!(observer.via_indexer_dal().watch_checkpoint().await?.block.height, 2);
    Ok(())
}

#[tokio::test]
async fn later_detector_rows_must_match_an_existing_proposal_path() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let wallets = &fixture.wallets;
    let (proposal, approval) = fixture.chain.lock().unwrap().bridge_update(
        &wallets.governance,
        &via_test_utils::utils::test_wallets().bridge,
        &wallets.verifiers,
    );
    fixture.chain.lock().unwrap().block(2, 0, vec![approval]);
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let (approved, stale) = {
        let mut chain = fixture.chain.lock().unwrap();
        let (nearer, again) =
            chain.bridge_update(&wallets.governance, &wallets.bridge, &wallets.verifiers);
        let approved = chain.block(3, 0, vec![again]);
        let stale = chain.block(4, 1, vec![]);
        chain.block(4, 0, vec![nearer]);
        chain.block(5, 0, vec![proposal]);
        (approved, stale)
    };
    let mut watcher = fixture.watcher(pool.clone())?;
    watcher.loop_iteration(&mut storage).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    assert_eq!((saved.block.height, saved.through().height), (2, 5));
    storage.via_l1_block_dal().insert_l1_block(3, approved.to_string()).await?;
    storage.via_l1_block_dal().insert_l1_block(4, stale.to_string()).await?;
    let error = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("disagree at block 4"), "{error:#}");
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?, saved);
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, None);
    storage.via_l1_block_dal().delete_l1_blocks(3).await?;
    fixture.sync_headers(&mut storage).await?;
    fixture.watcher(pool)?.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 3, None).await
}

#[tokio::test]
async fn stale_headers_below_a_missing_proposal_row_roll_back_the_verifier_wallets(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let old = &fixture.wallets;
    let next = bitcoin_chain::p2wpkh(2);
    let proposal = {
        let mut chain = fixture.chain.lock().unwrap();
        let (proposal, approval) = chain.bridge_update(
            &old.governance,
            &via_test_utils::utils::test_wallets().bridge,
            &old.verifiers,
        );
        let governance = chain.governance_update(&old.governance, &next);
        chain.block(2, 0, vec![governance, approval]);
        chain.block(3, 0, vec![]);
        chain.block(4, 0, vec![]);
        chain.block(5, 0, vec![]);
        chain.canonical.remove(&4);
        proposal
    };
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let required = {
        let mut chain = fixture.chain.lock().unwrap();
        chain.block(3, 1, vec![]);
        let hash = chain.block(4, 1, vec![proposal]);
        chain.block(5, 1, vec![]);
        hash
    };
    let mut watcher = fixture.watcher(pool.clone())?;
    let err = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(err.to_string().contains("disagree at block 3"), "{err:#}");
    assert_progress(&mut storage, 1, None).await?;
    assert_eq!(storage.via_indexer_dal().wallets_at(2).await?, *old);
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, None);

    recover(&pool, fixture.client.clone(), 3).await?;
    fixture.sync_headers(&mut storage).await?;
    watcher.loop_iteration(&mut storage).await?;
    let saved = storage.via_indexer_dal().watch_checkpoint().await?;
    assert_eq!(saved.block.height, 2);
    assert_eq!(saved.required.unwrap().hash, required);
    let wallets = storage.via_indexer_dal().wallets_at(2).await?;
    assert_eq!((wallets.governance, wallets.bridge), (next, old.bridge.clone()));
    fixture.watcher(pool)?.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 5, None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawal_scan_advances_and_records_once() -> anyhow::Result<()> {
    let (fixture, pool, mut watcher) = BitcoinFixture::with_withdrawal().await?;
    let mut storage = pool.connection().await?;
    let mut interrupted = storage.start_transaction().await?;
    watcher.loop_iteration(&mut interrupted).await?;
    fixture.assert_withdrawal_state(&mut interrupted, 2, Some(2)).await?;
    interrupted.rollback().await?;
    fixture.assert_withdrawal_state(&mut storage, 1, None).await?;
    let mut restarted = fixture.watcher(pool.clone())?;
    restarted.loop_iteration(&mut storage).await?;
    fixture.assert_withdrawal_state(&mut storage, 2, Some(2)).await?;
    let saved = fixture.chain.lock().unwrap().checkpoint(1);
    storage
        .via_indexer_dal()
        .advance_checkpoint("via_btc_watch", saved, &Default::default())
        .await?;
    let mut restarted = fixture.watcher(pool)?;
    restarted.loop_iteration(&mut storage).await?;
    fixture.assert_withdrawal_state(&mut storage, 2, Some(2)).await?;
    Ok(())
}

async fn import_payment_source(
    storage: &mut Connection<'_, Verifier>,
    bridge: &bitcoin::Address,
    source: BlockHash,
) -> anyhow::Result<()> {
    use via_verifier_types::withdrawal::{CompleteWithdrawalBatch, WithdrawalRequest};

    let proof = H256::repeat_byte(2);
    let batch = CompleteWithdrawalBatch {
        batch_number: 2,
        chain_id: 270,
        network: bitcoin::Network::Regtest,
        protocol_version: 1,
        blob_id: "batch".into(),
        pubdata_hash: H256::repeat_byte(9),
        start_block: 1,
        end_block: 1,
        pubdata: vec![1],
        receipts: vec![],
        withdrawals: vec![WithdrawalRequest {
            id: "02".repeat(10),
            receiver: bridge.clone(),
            amount: bitcoin::Amount::from_sat(10_000),
            l2_sender: zksync_types::Address::repeat_byte(3),
            l2_tx_hash: H256::repeat_byte(4),
            l2_tx_log_index: 0,
        }],
        nonpayable: vec![],
    };
    let parent = H256::repeat_byte(1);
    storage
        .via_votes_dal()
        .insert_votable_transaction(
            1,
            parent,
            H256::zero(),
            "fixture".into(),
            parent,
            "genesis".into(),
            "genesis".into(),
            "genesis".into(),
            Some((1, source)),
        )
        .await?;
    storage
        .via_votes_dal()
        .insert_votable_transaction(
            2,
            proof,
            parent,
            "fixture".into(),
            proof,
            "proof".into(),
            "data".into(),
            batch.blob_id.clone(),
            Some((1, source)),
        )
        .await?;
    sqlx::query("UPDATE via_votable_transactions SET is_finalized = TRUE, l1_batch_status = TRUE")
        .execute(storage.conn())
        .await?;
    let wallet = bridge.script_pubkey();
    storage
        .via_withdrawal_dal()
        .import_complete_batch(wallet.as_bytes(), proof.as_bytes(), &batch)
        .await?;
    Ok(())
}

async fn observed_payment(
) -> anyhow::Result<(BitcoinFixture, ConnectionPool<Verifier>, Connection<'static, Verifier>)> {
    let (fixture, pool, mut watcher) = BitcoinFixture::with_withdrawal().await?;
    let mut storage = pool.connection().await?;
    watcher.loop_iteration(&mut storage).await?;
    Ok((fixture, pool, storage))
}

#[tokio::test]
async fn replacement_proof_prevents_confirmation_in_the_same_scan() -> anyhow::Result<()> {
    use via_musig2::types::TransactionBuilderConfig;

    let (fixture, pool, mut storage) = observed_payment().await?;
    let source = fixture.chain.lock().unwrap().canonical[&1];
    let bridge = &fixture.wallets.bridge;
    import_payment_source(&mut storage, bridge, source).await?;
    fixture.add_block(3, Some((2, H256::repeat_byte(3), H256::repeat_byte(1))));
    fixture.add_block(4, None);
    fixture.sync_headers(&mut storage).await?;
    let mut watcher = fixture
        .watcher(pool)?
        .with_withdrawal_fulfillment(TransactionBuilderConfig::withdrawal(bridge.clone()), 3)?;
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 4, Some((2, 3))).await?;
    let result: (bool, bool, i64) = sqlx::query_as(
        "SELECT invalidated, fulfilled, (SELECT count(*) FROM via_withdrawal_fulfillments)
         FROM via_withdrawal_batches CROSS JOIN via_withdrawal_observations",
    )
    .fetch_one(storage.conn())
    .await?;
    assert_eq!(result, (true, false, 0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fulfillment_without_a_scan_checks_new_rows_inside_the_saved_proposal_path(
) -> anyhow::Result<()> {
    use via_musig2::types::TransactionBuilderConfig;

    let (fixture, pool, mut storage) = observed_payment().await?;
    let (source, saved, stale, active) = {
        let mut chain = fixture.chain.lock().unwrap();
        chain.block(3, 0, vec![]);
        let stale = chain.block(4, 1, vec![]);
        let active = chain.block(4, 0, vec![]);
        chain.block(5, 0, vec![]);
        let mut saved = chain.checkpoint(2);
        saved.required = Some(chain.checkpoint(5).block);
        (chain.canonical[&1], saved, stale, active)
    };
    storage
        .via_indexer_dal()
        .advance_checkpoint("via_btc_watch", saved, &Default::default())
        .await?;
    storage.via_l1_block_dal().insert_l1_block(4, stale.to_string()).await?;
    let bridge = &fixture.wallets.bridge;
    import_payment_source(&mut storage, bridge, source).await?;
    let restart = || -> anyhow::Result<_> {
        let mut reader = fixture.watcher(pool.clone())?;
        reader.config.block_confirmations = 3;
        reader.with_withdrawal_fulfillment(TransactionBuilderConfig::withdrawal(bridge.clone()), 3)
    };
    let accepted = "SELECT accepted_tip FROM via_withdrawal_fulfillments WHERE active";
    for detector_tip in [4, 5] {
        if detector_tip == 5 {
            storage.via_l1_block_dal().insert_l1_block(5, saved.through().hash.to_string()).await?;
        }
        let error = restart()?.loop_iteration(&mut storage).await.unwrap_err();
        assert!(error.to_string().contains("disagree at block 4"), "{error:#}");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(accepted).fetch_optional(storage.conn()).await?,
            None
        );
        assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, Some(saved));
        fixture.assert_withdrawal_state(&mut storage, 2, Some(2)).await?;
    }
    storage.via_l1_block_dal().delete_l1_blocks(2).await?;
    storage.via_l1_block_dal().insert_l1_block(4, active.to_string()).await?;
    storage.via_l1_block_dal().insert_l1_block(5, saved.through().hash.to_string()).await?;
    let before = fixture.requests.load(Ordering::SeqCst);
    restart()?.loop_iteration(&mut storage).await?;
    assert_eq!(fixture.requests.load(Ordering::SeqCst) - before, 3);
    assert_eq!(sqlx::query_scalar::<_, i64>(accepted).fetch_all(storage.conn()).await?, [5]);
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, Some(saved));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_withdrawal_block_preserves_observations_and_holds_across_restart(
) -> anyhow::Result<()> {
    let (fixture, pool, mut watcher) = BitcoinFixture::with_withdrawal().await?;
    let mut storage = pool.connection().await?;
    watcher.loop_iteration(&mut storage).await?;
    let original = fixture.chain.lock().unwrap().checkpoint(2);
    fixture.chain.lock().unwrap().block(2, 1, vec![]);
    let error = watcher.loop_iteration(&mut storage).await.unwrap_err();
    assert!(error.to_string().contains("replaced"), "{error}");
    let mut restarted = fixture.watcher(pool.clone())?;
    restarted.loop_iteration(&mut storage).await?;
    fixture.assert_withdrawal_state(&mut storage, 2, Some(2)).await?;
    assert_eq!(storage.via_indexer_dal().read_checkpoint("via_btc_watch").await?, Some(original));
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((2, 0)));
    let wallet = fixture.wallets.bridge.script_pubkey();
    assert!(storage
        .via_withdrawal_dal()
        .verify_withdrawal_wallet(wallet.as_bytes())
        .await
        .is_err());
    let observations =
        storage.via_withdrawal_dal().pending_withdrawal_observations(wallet.as_bytes()).await?;
    assert_eq!(observations.len(), 1);
    let inclusion = observations[0].inclusion.as_ref().unwrap();
    assert_eq!((inclusion.block_height, inclusion.block_hash), (2, original.block.hash));
    Ok(())
}

impl BitcoinFixture {
    async fn assert_withdrawal_state(
        &self,
        storage: &mut Connection<'_, Verifier>,
        position: u32,
        payment_height: Option<u32>,
    ) -> anyhow::Result<()> {
        assert_eq!(
            storage.via_indexer_dal().watch_checkpoint().await?.block.height,
            position
        );
        let expected = payment_height
            .map(|height| {
                let saved = self.chain.lock().unwrap();
                let txid = saved.block_by_hash(self.payment_hash.unwrap()).txdata.last().unwrap()
                    .compute_txid()
                    .to_byte_array()
                    .to_vec();
                let wallet = self.wallets.bridge.script_pubkey().into_bytes();
                (
                    vec![(wallet.clone(), txid.clone())],
                    vec![(
                        wallet,
                        format!("{:02x}", height as u8).repeat(10),
                        "observation".to_owned(),
                        txid,
                    )],
                )
            })
            .unwrap_or_default();
        let observations: Vec<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT wallet,txid FROM via_withdrawal_observations ORDER BY wallet,txid",
        )
        .fetch_all(storage.conn())
        .await?;
        let holds: Vec<(Vec<u8>, String, String, Vec<u8>)> =
            sqlx::query_as("SELECT wallet,reference,reason,source FROM via_withdrawal_holds ORDER BY wallet,reference,reason,source")
                .fetch_all(storage.conn()).await?;
        assert_eq!((observations, holds), expected);
        Ok(())
    }

    fn add_withdrawal(&mut self, height: u32) -> anyhow::Result<()> {
        use bitcoin::OutPoint;
        use via_musig2::{
            transaction_builder::TransactionBuilder,
            types::{TransactionBuilderConfig, TransactionOutput},
        };
        use via_test_utils::utils::generate_dummy_outputs;

        let mut outputs = generate_dummy_outputs(1, 10_000);
        outputs[0].script_pubkey = self.wallets.bridge.script_pubkey();
        let parent = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::from_consensus(height),
            input: vec![TxIn::default()],
            output: outputs,
        };
        let payment = TransactionBuilder::new(self.client.clone())?
            .build_fixed_bridge_tx(
                &[(OutPoint::new(parent.compute_txid(), 0), parent.output[0].clone())],
                vec![TransactionOutput {
                    output: parent.output[0].clone(),
                    op_return_data: Some(vec![height as u8; 10]),
                }],
                &TransactionBuilderConfig::withdrawal(self.wallets.bridge.clone()),
                1,
            )?
            .tx;
        self.payment_hash =
            Some(self.chain.lock().unwrap().block(height, 0, vec![parent, payment]));
        Ok(())
    }

    async fn with_withdrawal() -> anyhow::Result<(Self, ConnectionPool<Verifier>, VerifierBtcWatch)>
    {
        let mut fixture = Self::new()?;
        fixture.add_withdrawal(2)?;
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        fixture.seed(&mut pool.connection().await?, 1).await?;
        let watcher = fixture.watcher(pool.clone())?;
        Ok((fixture, pool, watcher))
    }
}

async fn recover(
    pool: &ConnectionPool<Verifier>,
    client: Arc<BitcoinClient>,
    divergence: i64,
) -> anyhow::Result<()> {
    pool.connection().await?.via_l1_block_dal().insert_reorg_metadata(divergence, 0).await?;
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(
        ViaVerifierBlockReverter::new(pool.clone(), ViaReorgDetectorConfig { poll_interval_ms: 10 }, client).run(receiver),
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if pool.connection().await.unwrap().via_l1_block_dal().has_reorg_in_progress().await.unwrap().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    stop.send(true)?;
    runner.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_above_lagging_cursor_imports_the_previously_skipped_proof() -> anyhow::Result<()>
{
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(156449, None);
    fixture.add_block(156450, None);
    fixture.add_block(156451, Some((266, H256::from_low_u64_be(266), H256::from_low_u64_be(265))));
    fixture.add_block(156456, None);
    let (pool, mut storage) = fixture.seeded_store(156449).await?;
    for batch in 1..=265 {
        sqlx::query("INSERT INTO via_votable_transactions(l1_batch_number,l1_batch_hash,prev_l1_batch_hash,proof_blob_id,proof_reveal_tx_id,pubdata_blob_id,pubdata_reveal_tx_id,da_identifier) VALUES($1,$2,$3,$4,$2,$5,$5,'fixture')")
            .bind(i64::from(batch))
            .bind(H256::from_low_u64_be(batch as u64).as_bytes())
            .bind(H256::from_low_u64_be((batch - 1) as u64).as_bytes())
            .bind(format!("proof-{batch}"))
            .bind(format!("batch-{batch}"))
            .execute(storage.conn()).await?;
    }
    recover(&pool, fixture.client.clone(), 156456).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 156449);
    fixture.chain.lock().unwrap().canonical.remove(&156456);
    let mut watcher = fixture.watcher(pool.clone())?;
    watcher.loop_iteration(&mut storage).await?;
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 156451);
    assert_eq!(
        storage.via_votes_dal().get_last_batch_in_canonical_chain().await?,
        Some((266, H256::from_low_u64_be(266).as_bytes().to_vec()))
    );
    Ok(())
}

async fn assert_gap_discarded(
    watcher: &mut VerifierBtcWatch,
    storage: &mut Connection<'_, Verifier>,
    expected: &str,
) -> anyhow::Result<()> {
    let error = watcher.loop_iteration(storage).await.unwrap_err();
    assert!(
        matches!(&error, MessageProcessorError::Internal(err) if format!("{err:#}").contains(expected)),
        "{error:#}"
    );
    assert!(!watcher.proofs_paused);
    assert_eq!(storage.via_indexer_dal().watch_positions().await?.unwrap().payments, None);
    assert_progress(storage, 1, None).await
}

#[tokio::test]
async fn a_proof_gap_on_a_branch_the_detector_rejected_does_not_pause_retries() -> anyhow::Result<()>
{
    let fixture = BitcoinFixture::new()?;
    let original = fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool)?;
    fixture.add_block(2, Some((3, H256::repeat_byte(3), H256::repeat_byte(2))));
    assert_gap_discarded(&mut watcher, &mut storage, "disagree at block 2").await?;
    fixture.chain.lock().unwrap().canonical.insert(2, original);
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 2, Some((1, 1))).await
}

#[tokio::test]
async fn a_discarded_proof_gap_does_not_pause_the_next_scan() -> anyhow::Result<()> {
    let mut fixture = BitcoinFixture::new()?;
    for h in 2..=4 {
        fixture.add_block(h, None);
    }
    let fork = fixture.add_block(5, Some((3, H256::repeat_byte(3), H256::repeat_byte(2))));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let source = fixture.chain.clone();
    let server = BitcoinRpcServer::new(None, false, move |_, req| {
        let mut chain = source.lock().unwrap();
        let reply = chain.answer(&req);
        if req["method"] == "getblock" && req["params"][0] == serde_json::json!(fork) {
            let proof = batch_proof(&mut chain, 1, H256::repeat_byte(1), H256::zero(), 5);
            chain.block(5, 1, vec![proof]);
        }
        reply
    })?;
    fixture.client = bitcoin_chain::regtest_client(&server.url("watcher"));
    let mut watcher = fixture.watcher(pool)?;
    assert_gap_discarded(&mut watcher, &mut storage, &format!("Bitcoin block {fork} replaced"))
        .await?;
    storage.via_l1_block_dal().delete_l1_blocks(4).await?;
    fixture.sync_headers(&mut storage).await?;
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 5, Some((1, 1))).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_gap_keeps_proof_effects_rolled_back_and_disables_readiness() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    fixture.add_block(3, Some((3, H256::repeat_byte(3), H256::repeat_byte(2))));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool.clone())?;
    let error = watcher.loop_iteration(&mut storage).await.unwrap_err();
    let MessageProcessorError::ProofContinuityGap(gap) = error else {
        panic!("unexpected gap error {error:?}");
    };
    assert_eq!((gap.expected_batch, gap.observed_batch), (2, 3));
    assert_eq!(gap.canonical_parent, Some(H256::repeat_byte(1)));
    assert_eq!(gap.observed_parent, H256::repeat_byte(2));
    let source = fixture.chain.lock().unwrap().checkpoint(3).block;
    let mut proof_txid = fixture.chain.lock().unwrap().block_by_hash(source.hash).txdata[1]
        .compute_txid()
        .to_byte_array();
    proof_txid.reverse();
    assert_eq!(gap.proof_txid, H256(proof_txid));
    assert_eq!((gap.source_height, gap.source_hash), (3, source.hash));
    assert!(watcher.proofs_paused);
    assert_progress(&mut storage, 1, None).await?;
    let positions = storage.via_indexer_dal().watch_positions().await?.unwrap();
    assert_eq!(positions.proof, fixture.chain.lock().unwrap().checkpoint(1));
    assert_eq!(positions.payments, Some(fixture.chain.lock().unwrap().checkpoint(3)));
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 1, None).await?;
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_gap_retains_payments_in_the_gap_scan_and_later_scans_across_restart(
) -> anyhow::Result<()> {
    for payment_in_gap_scan in [true, false] {
        let mut fixture = BitcoinFixture::new()?;
        fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
        fixture.add_block(3, Some((3, H256::repeat_byte(3), H256::repeat_byte(2))));
        if payment_in_gap_scan {
            fixture.add_withdrawal(4)?;
        }
        let (pool, mut storage) = fixture.seeded_store(1).await?;
        let mut watcher = fixture.watcher(pool.clone())?;
        assert!(matches!(
            watcher.loop_iteration(&mut storage).await,
            Err(MessageProcessorError::ProofContinuityGap(_))
        ));
        let first_payment_height = if payment_in_gap_scan { Some(4) } else { None };
        fixture.assert_withdrawal_state(&mut storage, 1, first_payment_height).await?;
        assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);

        if !payment_in_gap_scan {
            fixture.add_withdrawal(4)?;
            fixture.sync_headers(&mut storage).await?;
        }
        watcher.loop_iteration(&mut storage).await?;
        fixture.assert_withdrawal_state(&mut storage, 1, Some(4)).await?;
        let positions = storage.via_indexer_dal().watch_positions().await?.unwrap();
        assert_eq!(positions.proof, fixture.chain.lock().unwrap().checkpoint(1));
        assert_eq!(positions.payments, Some(fixture.chain.lock().unwrap().checkpoint(4)));
        assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);

        let mut restarted = fixture.watcher(pool)?;
        assert!(matches!(
            restarted.loop_iteration(&mut storage).await,
            Err(MessageProcessorError::ProofContinuityGap(_))
        ));
        restarted.loop_iteration(&mut storage).await?;
        fixture.assert_withdrawal_state(&mut storage, 1, Some(4)).await?;
        assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);
        assert_eq!(storage.via_indexer_dal().watch_positions().await?, Some(positions));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mature_payment_waits_for_a_repaired_proof_prefix_and_a_committed_rejoin(
) -> anyhow::Result<()> {
    use via_musig2::types::TransactionBuilderConfig;

    let (fixture, pool, mut db) = observed_payment().await?;
    let bridge = &fixture.wallets.bridge;
    let source = fixture.chain.lock().unwrap().canonical[&1];
    import_payment_source(&mut db, bridge, source).await?;
    let restart = || {
        fixture
            .watcher(pool.clone())?
            .with_withdrawal_fulfillment(TransactionBuilderConfig::withdrawal(bridge.clone()), 3)
    };
    let accepted = "SELECT accepted_tip FROM via_withdrawal_fulfillments WHERE active";
    // Without a gap the payment at height two matures at four, with three confirmations.
    let mut control = db.start_transaction().await?;
    let mut healthy = restart()?;
    for (tip, expected) in [(3, None), (4, Some(4_i64))] {
        fixture.add_block(tip, None);
        fixture.sync_headers(&mut control).await?;
        healthy.loop_iteration(&mut control).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(accepted).fetch_optional(control.conn()).await?,
            expected
        );
    }
    control.rollback().await?;

    fixture.add_block(3, Some((4, H256::repeat_byte(4), H256::repeat_byte(3))));
    fixture.add_block(4, None);
    fixture.sync_headers(&mut db).await?;
    let mut reader = restart()?;
    assert!(matches!(
        reader.loop_iteration(&mut db).await,
        Err(MessageProcessorError::ProofContinuityGap(_))
    ));
    assert_eq!(sqlx::query_scalar::<_, i64>(accepted).fetch_optional(db.conn()).await?, None);
    fixture.add_block(5, None);
    fixture.sync_headers(&mut db).await?;
    reader.loop_iteration(&mut db).await?;
    let paid = fixture.chain.lock().unwrap().checkpoint(5);
    let split = db.via_indexer_dal().watch_positions().await?.unwrap();
    assert_eq!(split.payments, Some(paid));
    fixture.assert_withdrawal_state(&mut db, 2, Some(2)).await?;

    // Simulate recovery of a missing row from the prefix without changing the Bitcoin fork.
    let block = fixture.chain.lock().unwrap().canonical[&2];
    db.via_votes_dal()
        .insert_votable_transaction(
            3,
            H256::repeat_byte(3),
            H256::repeat_byte(2),
            "fixture".into(),
            H256::repeat_byte(3),
            "proof3".into(),
            "data3".into(),
            "batch3".into(),
            Some((2, block)),
        )
        .await?;
    let mut interrupted = db.start_transaction().await?;
    restart()?.loop_iteration(&mut interrupted).await?;
    assert_eq!(interrupted.via_indexer_dal().ready_watch_checkpoint().await?, Some(paid));
    interrupted.rollback().await?;
    assert_eq!(db.via_indexer_dal().watch_positions().await?, Some(split));
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, None);
    fixture.assert_withdrawal_state(&mut db, 2, Some(2)).await?;
    restart()?.loop_iteration(&mut db).await?;
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, Some(paid));
    assert_progress(&mut db, 5, Some((4, 4))).await?;
    assert_eq!(sqlx::query_scalar::<_, i64>(accepted).fetch_optional(db.conn()).await?, None);
    restart()?.loop_iteration(&mut db).await?;
    assert_eq!(sqlx::query_scalar::<_, i64>(accepted).fetch_all(db.conn()).await?, [5]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_replay_checks_each_rotation_against_the_saved_payment_history() -> anyhow::Result<()>
{
    let fixture = BitcoinFixture::new()?;
    let first = fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    fixture.add_block(3, Some((2, H256::repeat_byte(2), H256::repeat_byte(1))));
    let next = bitcoin_chain::p2wpkh(2);
    let last = bitcoin_chain::p2wpkh(3);
    let bridge = via_test_utils::utils::test_wallets().bridge;
    assert_ne!(bridge, fixture.wallets.bridge);
    let proof = {
        let mut chain = fixture.chain.lock().unwrap();
        let rotation = chain.governance_update(&fixture.wallets.governance, &next);
        chain.block(4, 0, vec![rotation]);
        let rotation = chain.governance_update(&next, &last);
        let (proposal, approval) = chain.bridge_update(&next, &bridge, &fixture.wallets.verifiers);
        chain.block(5, 0, vec![rotation, proposal, approval]);
        chain.block_by_hash(first).txdata[1].compute_txid()
    };
    // The local prefix has the Bitcoin block but lacks its first proof.
    let (pool, mut db) = fixture.seeded_store(2).await?;
    let mut reader = fixture.watcher(pool.clone())?;
    assert!(matches!(
        reader.loop_iteration(&mut db).await,
        Err(MessageProcessorError::ProofContinuityGap(_))
    ));
    reader.loop_iteration(&mut db).await?;
    let positions = db.via_indexer_dal().watch_positions().await?.unwrap();
    assert_eq!(positions.payments, Some(fixture.chain.lock().unwrap().checkpoint(5)));
    let history = "SELECT id, tx_hash, l1_block_number FROM via_wallets WHERE l1_block_number > 2 ORDER BY id";
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(history).fetch_all(db.conn()).await?;
    assert_eq!(rows.len(), 4);
    let stopped = reader.loop_iteration(&mut db).await.unwrap_err();
    assert!(stopped.to_string().contains("withdrawal wallet changed"), "{stopped}");
    assert_eq!(db.via_indexer_dal().watch_positions().await?, Some(positions));
    db.via_votes_dal()
        .insert_votable_transaction(
            1,
            H256::repeat_byte(1),
            H256::zero(),
            "fixture".into(),
            via_verifier_types::utils::convert_txid_to_h256(proof),
            "proof1".into(),
            "data1".into(),
            "batch1".into(),
            Some((2, first)),
        )
        .await?;
    let mut corrupt = db.start_transaction().await?;
    sqlx::query("UPDATE via_wallets SET tx_hash = 'different' WHERE l1_block_number = 4")
        .execute(corrupt.conn())
        .await?;
    let error = fixture.watcher(pool.clone())?.loop_iteration(&mut corrupt).await.unwrap_err();
    assert!(error.to_string().contains("Wallet history differs"), "{error:#}");
    assert_eq!(corrupt.via_indexer_dal().watch_positions().await?, Some(positions));
    corrupt.rollback().await?;

    let mut replay = fixture.watcher(pool)?;
    replay.loop_iteration(&mut db).await?;
    assert_progress(&mut db, 4, Some((2, 2))).await?;
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, None);
    replay.loop_iteration(&mut db).await?;
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, positions.payments);
    assert_eq!(db.via_indexer_dal().wallets_at(3).await?, fixture.wallets);
    assert_eq!(db.via_indexer_dal().wallets_at(4).await?.governance, next);
    let active = db.via_indexer_dal().wallets_at(5).await?;
    assert_eq!(active.governance, last);
    assert_eq!(active.bridge, bridge);
    // Proofs can rejoin, but replay cannot rebind the withdrawal wallet.
    let stopped = replay.loop_iteration(&mut db).await.unwrap_err();
    assert!(stopped.to_string().contains("withdrawal wallet changed"), "{stopped}");
    assert_eq!(sqlx::query_as::<_, (i64, String, i64)>(history).fetch_all(db.conn()).await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_stops_at_each_chunk_and_never_skips_the_next_payment() -> anyhow::Result<()> {
    let mut fixture = BitcoinFixture::new()?;
    let chunk_end = 1 + zksync_config::configs::via_btc_watch::L1_BLOCKS_CHUNK;
    for height in 2..=chunk_end + 1 {
        fixture.add_block(height, None);
    }
    let paid = fixture.chain.lock().unwrap().checkpoint(chunk_end + 1);
    let next = paid.block.height + 1;
    fixture.add_withdrawal(next)?;
    let (pool, mut db) = fixture.seeded_store(1).await?;
    let mut tx = BTC_WATCH_OWNER.begin(&mut db).await?;
    tx.via_indexer_dal().advance_payments(paid, &Default::default()).await?;
    tx.commit().await?;

    fixture.watcher(pool.clone())?.loop_iteration(&mut db).await?;
    fixture.assert_withdrawal_state(&mut db, chunk_end, None).await?;
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, None);
    let mut restarted = fixture.watcher(pool)?;
    restarted.loop_iteration(&mut db).await?;
    fixture.assert_withdrawal_state(&mut db, paid.block.height, None).await?;
    assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, Some(paid));
    restarted.loop_iteration(&mut db).await?;
    fixture.assert_withdrawal_state(&mut db, next, Some(next)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejoin_keeps_the_furthest_proposal_from_either_position() -> anyhow::Result<()> {
    for (proof_end, payment_end) in [(5, 6), (6, 5)] {
        let fixture = BitcoinFixture::new()?;
        let (proof, paid, joined) = {
            let mut chain = fixture.chain.lock().unwrap();
            for height in 2..=6 {
                chain.block(height, 0, vec![]);
            }
            let mut proof = chain.checkpoint(1);
            proof.required = Some(chain.checkpoint(proof_end).block);
            let mut paid = chain.checkpoint(3);
            paid.required = Some(chain.checkpoint(payment_end).block);
            let mut joined = paid;
            joined.required = Some(chain.checkpoint(6).block);
            (proof, paid, joined)
        };
        let (pool, mut db) = fixture.seeded_store(1).await?;
        let mut tx = db.start_transaction().await?;
        tx.via_indexer_dal()
            .advance_checkpoint("via_btc_watch", proof, &Default::default())
            .await?;
        tx.via_indexer_dal().advance_payments(paid, &Default::default()).await?;
        tx.commit().await?;
        let mut reader = fixture.watcher(pool.clone())?;
        reader.config.block_confirmations = 3;
        reader.loop_iteration(&mut db).await?;
        assert_eq!(db.via_indexer_dal().ready_watch_checkpoint().await?, Some(joined));
        fixture.chain.lock().unwrap().block(6, 1, vec![]);
        let error = fixture.watcher(pool)?.loop_iteration(&mut db).await.unwrap_err();
        assert!(
            matches!(&error, MessageProcessorError::Internal(err)
            if err.downcast_ref::<zksync_types::btc_block::ReplacedBlock>()
                .is_some_and(|replaced| replaced.0 == joined.through())),
            "{error:#}"
        );
        assert_eq!(db.via_l1_block_dal().has_reorg_in_progress().await?, Some((6, 0)));
        assert_eq!(db.via_indexer_dal().watch_checkpoint().await?, joined);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_detector_cannot_clear_a_committed_scan_after_restart() -> anyhow::Result<()> {
    let (fixture, pool, mut storage) = pending_first_proof().await?;
    let (entered, fetched) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *fixture.fetch_barrier.lock().unwrap() = Some((entered, wait));
    let scan = spawn_scan(fixture.watcher(pool.clone())?, pool.clone());
    fetched.await?;
    let detector_pool = pool.clone();
    let detector = tokio::spawn(async move {
        let mut connection = detector_pool.connection().await?;
        let mut owner = connection.start_transaction().await?;
        owner.via_indexer_dal().lock_btc_watch().await?;
        owner.via_indexer_dal().lock_withdrawal_invalidation().await?;
        owner.via_l1_block_dal().insert_reorg_metadata(3, 0).await?;
        owner.commit().await
    });
    wait_for_owner_waiters(&mut storage, 1).await?;
    assert_progress(&mut storage, 1, None).await?;
    release.send(())?;
    scan.await??;
    detector.await??;
    assert_eq!(storage.via_l1_block_dal().has_reorg_in_progress().await?, Some((3, 0)));
    fixture.watcher(pool)?.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 3, Some((1, 1))).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_before_commit_and_restart_after_commit_keep_effects_with_progress(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool.clone())?;
    let mut interrupted = storage.start_transaction().await?;
    watcher.loop_iteration(&mut interrupted).await?;
    drop(interrupted);
    assert_progress(&mut storage, 1, None).await?;
    for _ in 0..2 {
        fixture.watcher(pool.clone())?.loop_iteration(&mut storage).await?;
    }
    assert_progress(&mut storage, 2, Some((1, 1))).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn valid_fork_still_replaces_the_canonical_suffix() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    fixture.add_block(3, Some((2, H256::repeat_byte(2), H256::repeat_byte(1))));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool.clone())?;
    watcher.loop_iteration(&mut storage).await?;
    fixture.add_block(4, Some((2, H256::repeat_byte(4), H256::repeat_byte(1))));
    fixture.sync_headers(&mut storage).await?;
    watcher.loop_iteration(&mut storage).await?;
    assert_progress(&mut storage, 4, Some((2, 4))).await?;
    assert!(!watcher.proofs_paused);
    Ok(())
}

async fn wait_for_owner_waiters(storage: &mut Connection<'_, Verifier>, count: i64) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND objid=$1::bigint::oid AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database())")
                .bind(BTC_WATCH_OWNER_LOCK_KEY).fetch_one(storage.conn()).await?;
            if waiting == count { break; }
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    }).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_owns_unchanged_height_before_scan_fetches() -> anyhow::Result<()> {
    let (fixture, pool, mut storage) = pending_first_proof().await?;
    let mut owner_connection = pool.connection().await?;
    let mut owner = owner_connection.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    let recovery_pool = pool.clone();
    let client = fixture.client.clone();
    let recovery = tokio::spawn(async move { recover(&recovery_pool, client, 3).await });
    wait_for_owner_waiters(&mut storage, 1).await?;
    let scan = spawn_scan(fixture.watcher(pool.clone())?, pool.clone());
    wait_for_owner_waiters(&mut storage, 2).await?;
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    owner.commit().await?;
    recovery.await??;
    scan.await??;
    assert_progress(&mut storage, 2, Some((1, 1))).await?;
    assert!(storage.via_l1_block_dal().list_l1_blocks(3, 1).await?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_genesis_pauses_but_wrong_sequential_parent_is_rejected() -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((3, H256::repeat_byte(3), H256::repeat_byte(2))));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut watcher = fixture.watcher(pool.clone())?;
    let MessageProcessorError::ProofContinuityGap(gap) = watcher.loop_iteration(&mut storage).await.unwrap_err() else {
        panic!("missing genesis must surface a typed gap");
    };
    assert_eq!((gap.expected_batch, gap.canonical_parent, gap.observed_batch), (1, None, 3));
    assert_eq!(storage.via_indexer_dal().watch_checkpoint().await?.block.height, 1);
    assert_eq!(storage.via_indexer_dal().ready_watch_checkpoint().await?, None);

    let fixture = BitcoinFixture::new()?;
    fixture.add_block(2, Some((1, H256::repeat_byte(1), H256::zero())));
    fixture.add_block(3, Some((2, H256::repeat_byte(2), H256::repeat_byte(9))));
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let mut reconstructed = fixture.watcher(pool)?;
    reconstructed.loop_iteration(&mut storage).await?;
    assert!(!reconstructed.proofs_paused);
    assert_progress(&mut storage, 3, Some((1, 1))).await?;
    Ok(())
}

#[tokio::test]
async fn header_owner_allows_wallet_checks_but_invalidation_gate_excludes_them(
) -> anyhow::Result<()> {
    let fixture = BitcoinFixture::new()?;
    let (pool, mut storage) = fixture.seeded_store(1).await?;
    let wallets = storage.via_indexer_dal().get_system_wallets_raw(1).await?.unwrap();
    let wallet = SystemWallets::try_from(wallets)?.bridge.script_pubkey();
    let mut owner_connection = pool.connection().await?;
    let mut owner = owner_connection.start_transaction().await?;
    owner.via_indexer_dal().lock_btc_watch().await?;
    storage.via_withdrawal_dal().verify_withdrawal_wallet(wallet.as_bytes()).await?;
    owner.via_indexer_dal().lock_withdrawal_invalidation().await?;
    let mut competing = storage.start_transaction().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'").execute(competing.conn()).await?;
    let error = competing.via_withdrawal_dal().verify_withdrawal_wallet(wallet.as_bytes()).await.unwrap_err();
    assert!(format!("{error:#}").contains("lock timeout"), "{error:#}");
    competing.rollback().await?;
    owner.commit().await?;
    storage.via_withdrawal_dal().verify_withdrawal_wallet(wallet.as_bytes()).await?;
    Ok(())
}
