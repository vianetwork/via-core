use std::collections::HashSet;

use anyhow::{ensure, Context};
use bincode::Options;
use bitcoin::{OutPoint, Transaction, Txid};
use bitcoincore_rpc::RawTx;
use zksync_types::via_btc_sender::{ViaBtcInscriptionRequest, ViaBtcInscriptionRequestHistory};

use super::{Inscriber, InscriptionData, COMMIT_TX_CHANGE_OUTPUT_INDEX};
use crate::types::InscriptionMessage;

pub struct SignedInscription {
    pub commit: Transaction,
    pub reveal: Transaction,
    pub fees: i64,
}

impl SignedInscription {
    pub fn saved_reveal(saved: &ViaBtcInscriptionRequestHistory) -> anyhow::Result<Transaction> {
        saved_transaction("reveal", saved.reveal_tx_id, &saved.signed_reveal_tx)
    }
}

fn saved_transaction(kind: &str, id: Txid, bytes: &[u8]) -> anyhow::Result<Transaction> {
    let tx: Transaction = decode(bytes).with_context(|| format!("Invalid saved Bitcoin {kind}"))?;
    ensure!(id == tx.compute_txid(), "Saved Bitcoin {kind} ID differs");
    Ok(tx)
}

// The sender has always stored bincode's fixed-width representation.
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len().try_into()?)
        .reject_trailing_bytes()
        .deserialize(bytes)?)
}

fn message(request: &ViaBtcInscriptionRequest) -> anyhow::Result<InscriptionMessage> {
    let bytes = request.inscription_message.as_deref().context("Missing inscription payload")?;
    decode(bytes).context("Invalid inscription payload")
}

impl Inscriber {
    pub async fn prepare_request(
        &self,
        request: &ViaBtcInscriptionRequest,
        withheld: Vec<(Txid, Vec<u8>)>,
    ) -> anyhow::Result<SignedInscription> {
        let mut reserved = HashSet::new();
        for (id, bytes) in withheld {
            // Bitcoin may not yet know the commit, or it may already offer its change.
            // A withheld reveal can still spend that change.
            let commit = saved_transaction("commit", id, &bytes)?;
            reserved.insert(OutPoint::new(id, COMMIT_TX_CHANGE_OUTPUT_INDEX));
            reserved.extend(commit.input.iter().map(|input| input.previous_output));
        }
        let info = self.prepare_with_reservations(&message(request)?, None, reserved).await?;
        let fees =
            info.reveal_tx_output_info._reveal_fee + info.commit_tx_output_info.commit_tx_fee;
        Ok(SignedInscription {
            commit: info.final_commit_tx.tx,
            reveal: info.final_reveal_tx.tx,
            fees: fees.to_sat().try_into()?,
        })
    }

    pub fn restore_request(
        &self,
        request: &ViaBtcInscriptionRequest,
        saved: &ViaBtcInscriptionRequestHistory,
    ) -> anyhow::Result<SignedInscription> {
        let commit = saved_transaction("commit", saved.commit_tx_id, &saved.signed_commit_tx)?;
        let reveal = SignedInscription::saved_reveal(saved)?;
        ensure!(
            saved.inscription_request_id == request.id,
            "Saved Bitcoin pair does not match request {}",
            request.id
        );
        // A txid omits the witness. Match the inscription and the wallet that actually signed it.
        let data = InscriptionData::new(
            &message(request)?,
            self.signer.get_secp_ref(),
            self.signer.get_internal_key()?,
            self.client.get_network(),
        )?;
        let wallet = self.signer.get_p2wpkh_script_pubkey();
        ensure!(
            commit.output.len() == 2
                && &commit.output[0].script_pubkey == wallet
                && commit.output[1].script_pubkey == data.script_pubkey
                && reveal.output.len() == 1
                && &reveal.output[0].script_pubkey == wallet
                && reveal.input.len() == 2
                && reveal.input[0].previous_output == OutPoint::new(saved.commit_tx_id, 0)
                && reveal.input[1].previous_output == OutPoint::new(saved.commit_tx_id, 1)
                && reveal.input[1].witness.iter().nth(1)
                    == Some(data.inscription_script.as_bytes()),
            "Saved inscription differs from the authorized wallet or message for request {}",
            request.id
        );
        Ok(SignedInscription { commit, reveal, fees: saved.actual_fees })
    }

    pub async fn broadcast_signed(&self, tx: &Transaction) -> anyhow::Result<()> {
        let expected = tx.compute_txid();
        let reply = self.client.broadcast_signed_transaction(&tx.raw_hex()).await?;
        ensure!(reply == expected, "Bitcoin acknowledged a different transaction for {expected}");
        Ok(())
    }
}

// Both senders use the same admission and recovery order with their own DAL and wallet role.
#[macro_export]
macro_rules! inscription_manager {
    ($db:ty, $dal:ident, $authorize:ident) => {
        #[derive(Debug)]
        pub struct ViaBtcInscriptionManager {
            inscriber: $crate::inscriber::Inscriber,
            observer: Option<$crate::inscriber::observer::SenderObserver>,
            config: zksync_config::ViaBtcSenderConfig,
            watch_confirmations: u64,
            pool: ConnectionPool<$db>,
        }

        impl ViaBtcInscriptionManager {
            pub fn new(
                inscriber: $crate::inscriber::Inscriber,
                pool: ConnectionPool<$db>,
                config: zksync_config::ViaBtcSenderConfig,
                watch_confirmations: u64,
                observer_client: Option<std::sync::Arc<dyn $crate::traits::BitcoinOps>>,
            ) -> Self {
                let observer = start_observer(observer_client, &inscriber, &pool, &config);
                Self { inscriber, observer, config, pool, watch_confirmations }
            }

            pub(crate) async fn loop_iteration(
                &mut self,
                storage: &mut Connection<'_, $db>,
            ) -> anyhow::Result<()> {
                if let Some(observer) = &self.observer {
                    observer.invalidate();
                }
                if storage.via_l1_block_dal().has_reorg_in_progress().await?.is_some() {
                    return Ok(());
                }
                let result = self.process_next(storage).await;
                // Unacknowledged attempts must stay visible to the overdue alert.
                if let Some(observer) = &self.observer {
                    if !result.as_ref().is_err_and(|e| e.is::<zksync_types::btc_block::ReplacedBlock>()) {
                        observer.refresh(result.as_ref().ok().and_then(Option::as_ref), self.config.poll_interval());
                    }
                }
                result.map(drop)
            }

            async fn process_next(&self, storage: &mut Connection<'_, $db>) -> anyhow::Result<Option<bitcoin::Transaction>> {
                let Some((request, saved)) = storage.$dal().next_inscription().await? else {
                    return Ok(None);
                };
                if let Some(pair) = &saved {
                    let client = self.inscriber.get_client().await;
                    match client.check_tx_confirmation(&pair.reveal_tx_id, self.config.block_confirmations).await {
                        Ok(confirmed) => {
                            let reveal = SignedInscription::saved_reveal(pair)?;
                            if !confirmed {
                                return Ok(Some(reveal));
                            }
                            self.confirm(storage, &request, pair).await?;
                            return Ok(None);
                        }
                        Err(error) => tracing::warn!(request = request.id, %error, "Cannot locate saved Bitcoin reveal"),
                    }
                }
                // Funding spends every available input. Resolve one pair before preparing the next.
                if self.config.max_txs_in_flight > 0 {
                    return self.send_inscription_tx(storage, &request, saved.as_ref()).await.map(Some);
                }
                Ok(None)
            }

            pub(crate) async fn send_inscription_tx(
                &self,
                storage: &mut Connection<'_, $db>,
                request: &ViaBtcInscriptionRequest,
                history: Option<&ViaBtcInscriptionRequestHistory>,
            ) -> anyhow::Result<bitcoin::Transaction> {
                let (saved, wallets) = storage.via_indexer_dal().inscription_source().await?;
                wallets.$authorize(self.inscriber.inscriber_address()?)?;
                let pair = match history {
                    Some(row) => self.inscriber.restore_request(request, row)?,
                    None => self.prepare(storage, request).await?,
                };
                let check_tip = || self.inscriber.verified_tip(saved);
                let mut indexer = storage.via_indexer_dal();
                let (mut tx, height) = indexer
                    .admit_inscription(saved, &wallets, self.watch_confirmations, check_tip())
                    .await?;
                // A competing sender may have saved a pair, or a proof replacement removed this vote.
                if !matches!(tx.$dal().next_inscription().await?,
                    Some((r, h)) if r == *request && h.as_ref() == history
                ) {
                    // A queued rollback keeps the reader lock until this connection is used again.
                    tx.rollback().await?;
                    anyhow::bail!("Inscription request {} changed before broadcast", request.id);
                }
                let attempt = match history {
                    Some(row) => row.id,
                    None => tx.$dal().insert_inscription_request_history(
                        Self::stored_id(&pair.commit.compute_txid()),
                        Self::stored_id(&pair.reveal.compute_txid()),
                        request.id,
                        &bincode::serialize(&pair.commit)?,
                        &bincode::serialize(&pair.reveal)?,
                        pair.fees,
                        height,
                    ).await?,
                };
                tx.commit().await?;

                let latency = METRICS.broadcast_time.start();
                // A lost commit reply does not tell us whether Bitcoin accepted it.
                let commit = self.inscriber.broadcast_signed(&pair.commit).await;

                // The proof can be replaced while Bitcoin handles the commit.
                // Recheck before publishing the reveal and keep the lock through the handoff.
                let (mut tx, _) = indexer
                    .admit_inscription(saved, &wallets, self.watch_confirmations, check_tip())
                    .await?;
                if !matches!(tx.$dal().next_inscription().await?,
                    Some((r, Some(row))) if r == *request && row.id == attempt
                ) {
                    tx.rollback().await?;
                    anyhow::bail!("Inscription request {} changed before reveal", request.id);
                }
                let result = self.inscriber.broadcast_signed(&pair.reveal).await;
                latency.observe();
                tx.commit().await?;
                result.inspect_err(|_| { METRICS.l1_transient_errors.inc(); })
                    .with_context(|| format!(
                        "Bitcoin reveal {} unacknowledged (commit acknowledged: {})",
                        pair.reveal.compute_txid(), commit.is_ok()
                    ))?;
                Ok(pair.reveal)
            }
        }
    };
}
