#[cfg(test)]
pub(crate) mod tests {
    use crate::btc_inscription_aggregator::test_support::tests::run_aggregator;
    use std::sync::Arc;
    use via_btc_client::inscriber::test_utils::{MockBitcoinOpsConfig, MockBroadcasts};
    use zksync_config::ViaBtcSenderConfig;
    use zksync_dal::{ConnectionPool, Core, CoreDal};
    use zksync_node_test_utils::l1_batch_metadata_to_commitment_artifacts;
    use zksync_types::{
        btc_block::ScanCheckpoint, btc_inscription_operations::ViaBtcInscriptionRequestType,
    };

    use crate::tests::utils::{
        create_l1_batch, default_l1_batch_metadata, get_btc_sender_config,
        get_inscription_manager_mock, ViaAggregatorTest,
    };

    #[tokio::test]
    async fn a_reorg_withdraws_the_observed_sender_gauges() -> anyhow::Result<()> {
        use std::{sync::Arc, time::Duration};

        use via_btc_client::inscriber::test_utils::{get_mock_inscriber_and_conditions, MockBitcoinOps};
        use vise::{Format, MetricsCollection};

        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut config = get_btc_sender_config(1, 1);
        config.wallet_address = "synthetic".into();
        config.poll_interval = 15_000;
        let mut fixture = single_batch(pool.clone(), config.clone()).await;
        let rpc = MockBitcoinOps::new(MockBitcoinOpsConfig { balance: 123, ..Default::default() });
        let mut manager = super::super::ViaBtcInscriptionManager::new(
            get_mock_inscriber_and_conditions(Default::default()),
            pool,
            config,
            0,
            Some(Arc::new(rpc)),
        );
        let registry = MetricsCollection::default().collect();
        let scrape = || {
            let mut out = String::new();
            registry.encode(&mut out, Format::Prometheus).unwrap();
            out
        };
        let balance = "via_btc_sender_btc_sender_account_balance";
        assert!(!scrape().contains(balance));
        let output = tokio::time::timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = poll.tick() => manager.loop_iteration(&mut fixture.storage).await?,
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {
                        let output = scrape();
                        if output.contains(balance) {
                            return anyhow::Ok(output);
                        }
                    }
                }
            }
        })
        .await??;
        assert!(output
            .contains(r#"via_btc_sender_btc_sender_account_balance{address="synthetic"} 123"#));
        assert!(output.contains("via_btc_sender_inflight_inscriptions 0"));
        assert!(output.contains("via_btc_sender_pending_inscription_requests 0"));
        fixture.storage.via_l1_block_dal().insert_reorg_metadata(2, 0).await?;
        manager.loop_iteration(&mut fixture.storage).await?;
        assert!(!scrape().contains(balance));
        Ok(())
    }

    #[tokio::test]
    async fn test_btc_inscription_manager_when_no_inscription_request() {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let config = get_btc_sender_config(1, 1);
        let header = create_l1_batch(0);
        let mut fixture = ViaAggregatorTest::new(
            header.protocol_version.unwrap(),
            header.base_system_contracts_hashes,
            pool.clone(),
            None,
        )
        .await;
        fixture.create_genesis_l1_batch().await.unwrap();
        run_manager(pool.clone(), config, MockBitcoinOpsConfig::default()).await;
        let mut db = pool.connection().await.unwrap();
        assert!(db.btc_sender_dal().next_inscription().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_btc_inscription_manager_run_one_inscription_request() {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let config = get_btc_sender_config(1, 1);
        let mut mock_btc_ops_config = MockBitcoinOpsConfig::default();
        mock_btc_ops_config.set_block_height(1);

        let mut aggregator_test = single_batch(pool.clone(), config.clone()).await;

        run_aggregator(pool.clone(), config.clone()).await;

        assert_eq!(
            aggregator_test.storage.via_blocks_dal().pending_inscriptions(1).await.unwrap(),
            (0, Some(0), 1)
        );

        run_manager(pool.clone(), config.clone(), mock_btc_ops_config.clone()).await;

        assert_inflight_request(
            &mut aggregator_test,
            ViaBtcInscriptionRequestType::CommitL1BatchOnchain,
        )
        .await;

        let db = &mut aggregator_test.storage;
        assert_eq!(db.via_blocks_dal().pending_inscriptions(0).await.unwrap(), (1, Some(0), 0));
        assert_eq!(db.via_blocks_dal().pending_inscriptions(1).await.unwrap(), (1, Some(1), 0));
        let id = db.btc_sender_dal().next_inscription().await.unwrap().unwrap().0.id;
        let mut stats = db
            .via_blocks_dal()
            .inscription_batch_statistics(&[id as i32, -1, id as i32])
            .await
            .unwrap();
        stats.sort_by_key(|(index, _)| *index);
        assert_eq!(
            stats.iter().map(|(index, row)| (*index, row.number.0)).collect::<Vec<_>>(),
            [(0, 1), (2, 1)]
        );
        let mut retry = db.start_transaction().await.unwrap();
        retry
            .btc_sender_dal()
            .insert_inscription_request_history(&[5; 32], &[6; 32], id, &[], &[], 1, 2)
            .await
            .unwrap();
        assert_eq!(retry.via_blocks_dal().pending_inscriptions(1).await.unwrap(), (1, Some(0), 0));
        assert_eq!(retry.via_blocks_dal().pending_inscriptions(2).await.unwrap(), (1, Some(1), 0));
        retry.rollback().await.unwrap();

        // Simulate block mint and transaction execution on chain
        mock_btc_ops_config.set_block_height(2);
        mock_btc_ops_config.set_tx_confirmation(true);

        run_manager(pool.clone(), config.clone(), mock_btc_ops_config.clone()).await;

        assert_eq!(
            aggregator_test.storage.via_blocks_dal().pending_inscriptions(2).await.unwrap(),
            (0, Some(0), 0)
        );

        mock_btc_ops_config.set_block_height(3);
        mock_btc_ops_config.set_tx_confirmation(false);

        // Create a commit proof inscription request
        run_aggregator(pool.clone(), config.clone()).await;

        let network = Arc::new(MockBroadcasts::default());
        mock_btc_ops_config.broadcasts = Some(network.clone());
        let mut manager =
            get_inscription_manager_mock(pool.clone(), config.clone(), mock_btc_ops_config.clone())
                .await;
        let err = manager.loop_iteration(&mut aggregator_test.storage).await.unwrap_err();
        assert!(format!("{err:#}").contains("not caught up"), "{err:#}");
        assert!(network.sent.lock().unwrap().is_empty());
        assert_eq!(
            aggregator_test.storage.via_blocks_dal().pending_inscriptions(0).await.unwrap().0,
            0
        );
        let saved = ScanCheckpoint::at(3, "03".repeat(32).parse().unwrap());
        aggregator_test
            .storage
            .via_indexer_dal()
            .advance_checkpoint("via_btc_watch", saved, &Default::default())
            .await
            .unwrap();
        run_manager(pool.clone(), config.clone(), mock_btc_ops_config.clone()).await;

        assert_inflight_request(
            &mut aggregator_test,
            ViaBtcInscriptionRequestType::CommitProofOnchain,
        )
        .await;
    }

    #[tokio::test]
    async fn lost_replies_and_concurrent_senders_reuse_the_saved_batch() -> anyhow::Result<()> {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut config = get_btc_sender_config(1, 1);
        config.max_txs_in_flight = 4;
        let mut db = single_batch(pool.clone(), config.clone()).await.storage;
        run_aggregator(pool.clone(), config.clone()).await;
        let network =
            Arc::new(MockBroadcasts { lost_replies: vec![1, 2, 3], ..Default::default() });
        let mut source = MockBitcoinOpsConfig {
            broadcasts: Some(network.clone()),
            block_height: 1,
            ..Default::default()
        };
        let mut sender =
            get_inscription_manager_mock(pool.clone(), config.clone(), source.clone()).await;
        let (request, first) = db.btc_sender_dal().next_inscription().await?.unwrap();
        assert!(first.is_none());
        let error = sender.loop_iteration(&mut db).await.unwrap_err();
        assert!(format!("{error:#}").contains("unacknowledged"), "{error:#}");
        let saved = db.btc_sender_dal().next_inscription().await?.unwrap().1.unwrap();
        assert_eq!(db.via_blocks_dal().pending_inscriptions(1).await?, (1, Some(1), 0));
        // A sender that already picked up the unsigned request must discard its own pair.
        let stale = sender.send_inscription_tx(&mut db, &request, None).await.unwrap_err();
        assert!(format!("{stale:#}").contains("changed before broadcast"), "{stale:#}");
        drop(sender);

        source.fee_rate = 17;
        run_manager(pool.clone(), config.clone(), source.clone()).await;
        assert_eq!(network.sent.lock().unwrap().len(), 2);
        source.reveal_missing = true;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_manager(pool.clone(), config.clone(), source.clone()),
        )
        .await?;
        {
            let sent = network.sent.lock().unwrap();
            assert_eq!(sent.len(), 4);
            assert_eq!(sent[..2], sent[2..]);
            assert_eq!(saved.signed_commit_tx, bincode::serialize(&sent[0])?);
            assert_eq!(saved.signed_reveal_tx, bincode::serialize(&sent[1])?);
        }
        assert!(db.btc_sender_dal().next_inscription().await?.unwrap().1 == Some(saved));
        source.reveal_missing = false;
        source.set_tx_confirmation(true);
        run_manager(pool, config, source).await;
        assert!(db.btc_sender_dal().next_inscription().await?.is_none());
        assert_eq!(network.sent.lock().unwrap().len(), 4);
        Ok(())
    }

    async fn run_manager(
        pool: ConnectionPool<Core>,
        config: ViaBtcSenderConfig,
        mock_btc_ops_config: MockBitcoinOpsConfig,
    ) {
        let mut manager =
            get_inscription_manager_mock(pool.clone(), config, mock_btc_ops_config).await;
        manager.loop_iteration(&mut pool.connection().await.unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn public_run_submits_request_and_stops() {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let mut config = get_btc_sender_config(1, 1);
        config.poll_interval = 60_000;
        let mut fixture = single_batch(pool.clone(), config.clone()).await;
        run_aggregator(pool.clone(), config.clone()).await;
        let request = fixture
            .storage
            .btc_sender_dal()
            .pending_requests(1)
            .await
            .unwrap()
            .remove(0);
        let lagging = get_inscription_manager_mock(
            pool.clone(),
            config.clone(),
            MockBitcoinOpsConfig::default(),
        )
        .await;
        let err =
            lagging.send_inscription_tx(&mut fixture.storage, &request, None).await.unwrap_err();
        assert!(err.to_string().contains("Bitcoin tip below"), "{err:#}");
        assert!(fixture
            .storage
            .via_l1_block_dal()
            .has_reorg_in_progress()
            .await
            .unwrap()
            .is_none());
        assert_eq!(fixture.storage.via_blocks_dal().pending_inscriptions(0).await.unwrap().0, 0);
        let caught_up = MockBitcoinOpsConfig { block_height: 1, ..Default::default() };
        let manager = get_inscription_manager_mock(pool, config, caught_up).await;
        let (stop, receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(manager.run(receiver));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                assert!(!task.is_finished(), "manager exited before submitting the request");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                let saved = fixture.storage.btc_sender_dal().saved_inscription(request.id).await.unwrap();
                if saved.is_some() {
                    break;
                }
            }
        })
        .await
        .expect("manager did not submit the request");
        stop.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("manager ignored stop")
            .unwrap()
            .unwrap();
    }

    async fn single_batch(
        pool: ConnectionPool<Core>,
        config: ViaBtcSenderConfig,
    ) -> ViaAggregatorTest {
        let header = create_l1_batch(1);
        let mut fixture = ViaAggregatorTest::new(
            header.protocol_version.unwrap(),
            header.base_system_contracts_hashes,
            pool.clone(),
            Some(config),
        )
        .await;
        fixture.create_genesis_l1_batch().await.unwrap();
        fixture
            .insert_l1_batch(
                header.clone(),
                l1_batch_metadata_to_commitment_artifacts(&default_l1_batch_metadata()),
            )
            .await;
        fixture.insert_proof_da(header.number).await;

        fixture
    }

    async fn assert_inflight_request(
        fixture: &mut ViaAggregatorTest,
        kind: ViaBtcInscriptionRequestType,
    ) {
        let (request, history) =
            fixture.storage.btc_sender_dal().next_inscription().await.unwrap().unwrap();
        let history = history.expect("missing saved pair");
        assert_eq!(history.inscription_request_id, request.id);
        assert!(history.confirmed_at.is_none());
        assert_eq!(fixture.storage.via_blocks_dal().pending_inscriptions(0).await.unwrap().0, 1);
        assert!(request.confirmed_inscriptions_request_history_id.is_none());
        assert_eq!(request.request_type, kind.to_string());
    }
}
