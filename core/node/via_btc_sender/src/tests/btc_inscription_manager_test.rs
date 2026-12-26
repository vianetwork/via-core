#[cfg(test)]
pub(crate) mod tests {
    use crate::btc_inscription_aggregator::test_support::tests::run_aggregator;
    use via_btc_client::inscriber::test_utils::MockBitcoinOpsConfig;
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
        assert!(pool
            .connection()
            .await
            .unwrap()
            .btc_sender_dal()
            .list_inflight_inscription_ids()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_btc_inscription_manager_run_one_inscription_request() {
        let pool = ConnectionPool::<Core>::test_pool().await;
        let config = get_btc_sender_config(1, 1);
        let mut mock_btc_ops_config = MockBitcoinOpsConfig::default();
        mock_btc_ops_config.set_block_height(1);

        let mut aggregator_test = single_batch(pool.clone(), config.clone()).await;

        run_aggregator(pool.clone(), config.clone()).await;

        let inflight_inscriptions =
            aggregator_test.storage.btc_sender_dal().list_inflight_inscription_ids().await.unwrap();

        assert_eq!(inflight_inscriptions.len(), 0);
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
        let id = db.btc_sender_dal().list_inflight_inscription_ids().await.unwrap()[0];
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

        let inflight_inscription_ids =
            aggregator_test.storage.btc_sender_dal().list_inflight_inscription_ids().await.unwrap();
        assert_eq!(inflight_inscription_ids.len(), 0);
        assert_eq!(
            aggregator_test.storage.via_blocks_dal().pending_inscriptions(2).await.unwrap(),
            (0, Some(0), 0)
        );

        mock_btc_ops_config.set_block_height(3);
        mock_btc_ops_config.set_tx_confirmation(false);

        // Create a commit proof inscription request
        run_aggregator(pool.clone(), config.clone()).await;

        let mut manager =
            get_inscription_manager_mock(pool.clone(), config.clone(), mock_btc_ops_config.clone())
                .await;
        let broadcasts = crate::metrics::METRICS.l1_transient_errors.get();
        let err = manager.loop_iteration(&mut aggregator_test.storage).await.unwrap_err();
        assert!(format!("{err:#}").contains("not caught up"), "{err:#}");
        assert_eq!(crate::metrics::METRICS.l1_transient_errors.get(), broadcasts);
        assert!(aggregator_test
            .storage
            .btc_sender_dal()
            .list_inflight_inscription_ids()
            .await
            .unwrap()
            .is_empty());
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
            .list_new_inscription_request(10)
            .await
            .unwrap()
            .remove(0);
        let mut lagging = get_inscription_manager_mock(
            pool.clone(),
            config.clone(),
            MockBitcoinOpsConfig::default(),
        )
        .await;
        let err = lagging.send_inscription_tx(&mut fixture.storage, &request).await.unwrap_err();
        assert!(err.to_string().contains("Bitcoin tip below"), "{err:#}");
        assert!(fixture
            .storage
            .via_l1_block_dal()
            .has_reorg_in_progress()
            .await
            .unwrap()
            .is_none());
        assert!(fixture
            .storage
            .btc_sender_dal()
            .list_inflight_inscription_ids()
            .await
            .unwrap()
            .is_empty());
        let caught_up = MockBitcoinOpsConfig { block_height: 1, ..Default::default() };
        let manager = get_inscription_manager_mock(pool, config, caught_up).await;
        let (stop, receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(manager.run(receiver));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                assert!(!task.is_finished(), "manager exited before submitting the request");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                let inflight =
                    fixture.storage.btc_sender_dal().list_inflight_inscription_ids().await.unwrap();
                if !inflight.is_empty() {
                    assert_eq!(inflight, vec![request.id]);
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
        let ids = fixture.storage.btc_sender_dal().list_inflight_inscription_ids().await.unwrap();
        assert_eq!(ids.len(), 1);
        let request = fixture
            .storage
            .btc_sender_dal()
            .get_inscription_request(ids[0])
            .await
            .unwrap()
            .unwrap();
        assert!(request.confirmed_inscriptions_request_history_id.is_none());
        assert_eq!(request.request_type, kind.to_string());
    }
}
