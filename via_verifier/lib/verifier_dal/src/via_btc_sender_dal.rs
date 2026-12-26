use std::str::FromStr;

use bitcoin::Txid;
use zksync_db_connection::{connection::Connection, instrument::InstrumentExt};
use zksync_types::via_btc_sender::{ViaBtcInscriptionRequest, ViaBtcInscriptionRequestHistory};

use crate::Verifier;

#[derive(Debug)]
pub struct ViaBtcSenderDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Verifier>,
}

impl ViaBtcSenderDal<'_, '_> {
    pub async fn via_save_btc_inscriptions_request(
        &mut self,
        inscription_request_type: String,
        inscription_message: Vec<u8>,
        predicted_fee: u64,
    ) -> sqlx::Result<ViaBtcInscriptionRequest> {
        let inscription_request = sqlx::query_as!(
            ViaBtcInscriptionRequest,
            r#"
            INSERT INTO
            via_btc_inscriptions_request (
                request_type, inscription_message, predicted_fee, created_at, updated_at
            )
            VALUES
            ($1, $2, $3, NOW(), NOW())
            RETURNING
            *
            "#,
            inscription_request_type,
            inscription_message,
            predicted_fee as i64,
        )
        .fetch_one(self.storage.conn())
        .await?;
        Ok(inscription_request)
    }

    // A replacement removes the vote link but cannot revoke a signed transaction.
    zksync_db_connection::bitcoin_sender_queries!(
        "JOIN via_l1_batch_vote_inscription_request v ON v.vote_l1_batch_inscription_id = r.id",
        String,
        Txid::from_str
    );

    pub async fn withheld_commits(&mut self) -> anyhow::Result<Vec<(Txid, Vec<u8>)>> {
        let commits = sqlx::query!(
            r#"
            SELECT h.commit_tx_id, h.signed_commit_tx
            FROM via_btc_inscriptions_request r
            JOIN via_btc_inscriptions_request_history h ON h.inscription_request_id = r.id
            LEFT JOIN via_l1_batch_vote_inscription_request v ON v.vote_l1_batch_inscription_id = r.id
            WHERE v.votable_transaction_id IS NULL AND r.confirmed_inscriptions_request_history_id IS NULL
            "#
        )
        .instrument("withheld_commits")
        .fetch_all(self.storage)
        .await?;
        commits
            .into_iter()
            .map(|row| Ok((row.commit_tx_id.parse()?, row.signed_commit_tx)))
            .collect()
    }
}
