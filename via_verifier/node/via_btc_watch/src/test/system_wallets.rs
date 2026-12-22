#[cfg(test)]
mod tests {
    // jscpd:ignore-start Separate wallet processor and DAL schema per node.
    use std::sync::Arc;

    use via_btc_client::indexer::BitcoinInscriptionIndexer;
    use via_test_utils::{
        bitcoin_chain::{fixture_wallets, p2wpkh},
        utils::{test_wallets, wallet_update_block},
    };
    use via_verifier_dal::{ConnectionPool, Verifier, VerifierDal};
    use zksync_types::via_wallet::{SystemWallets, SystemWalletsDetails};

    use crate::{message_processors::SystemWalletProcessor, MessageProcessor};

    #[tokio::test]
    async fn test_update_sequencer_wallet() -> anyhow::Result<()> {
        check_update(SystemWallets { sequencer: p2wpkh(5), ..test_wallets() }).await
    }

    #[tokio::test]
    async fn test_update_governance_wallet() -> anyhow::Result<()> {
        check_update(SystemWallets { governance: p2wpkh(6), ..test_wallets() }).await
    }

    #[tokio::test]
    async fn test_update_bridge_wallet_with_4_new_verifiers_when_old_3() -> anyhow::Result<()> {
        check_update(bridge_update(4)).await
    }

    #[tokio::test]
    async fn test_update_bridge_wallet_with_2_new_verifiers_when_old_3() -> anyhow::Result<()> {
        check_update(bridge_update(2)).await
    }

    #[tokio::test]
    async fn test_update_governance_bridge_wallet_and_sequencer() -> anyhow::Result<()> {
        check_update(SystemWallets {
            governance: p2wpkh(6),
            sequencer: p2wpkh(5),
            ..bridge_update(4)
        })
        .await
    }

    fn bridge_update(count: u8) -> SystemWallets {
        SystemWallets {
            bridge: fixture_wallets().bridge,
            verifiers: (1..=count).map(p2wpkh).collect(),
            ..test_wallets()
        }
    }

    async fn check_update(expected: SystemWallets) -> anyhow::Result<()> {
        let (_server, client) = wallet_update_block(&expected).await?;
        let initial = test_wallets();
        let pool = ConnectionPool::<Verifier>::test_pool().await;
        let mut storage = pool.connection().await?;
        let seed = SystemWalletsDetails::try_from(initial.clone())?;
        storage.via_wallet_dal().insert_wallets(&seed, 0).await?;
        let mut indexer = BitcoinInscriptionIndexer::new(client.clone(), Arc::new(initial.clone()));
        let messages = indexer.process_block(1).await?;
        let changed_height = SystemWalletProcessor::new(client)
            .process_messages(&mut storage, messages, &mut indexer)
            .await?;

        assert_eq!(changed_height, Some(1));
        assert_eq!(*indexer.get_state(), initial);
        for (height, wallets) in [(0, initial), (1, expected)] {
            let rows = storage.via_wallet_dal().get_system_wallets_raw(height).await?.unwrap();
            assert_eq!(SystemWallets::try_from(rows)?, wallets);
        }
        Ok(())
    }
    // jscpd:ignore-end
}
