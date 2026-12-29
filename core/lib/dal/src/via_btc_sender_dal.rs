use bitcoin::{hashes::Hash, Txid};
use zksync_db_connection::{connection::Connection, error::DalResult, instrument::InstrumentExt};
use zksync_types::{
    via_btc_sender::{ViaBtcInscriptionRequest, ViaBtcInscriptionRequestHistory},
    L1BatchNumber,
};

use crate::Core;

#[derive(Debug)]
pub struct ViaBtcSenderDal<'a, 'c> {
    pub(crate) storage: &'a mut Connection<'c, Core>,
}

impl ViaBtcSenderDal<'_, '_> {
    /// Insert a btc inscription request.
    pub async fn via_save_btc_inscriptions_request(
        &mut self,
        l1_batch_number: L1BatchNumber,
        inscription_request_type: String,
        inscription_message: Vec<u8>,
        predicted_fee: u64,
    ) -> DalResult<i64> {
        let record = sqlx::query!(
            r#"
            INSERT INTO
            via_btc_inscriptions_request (
                l1_batch_number,
                request_type,
                inscription_message,
                predicted_fee,
                created_at,
                updated_at
            )
            VALUES
            ($1, $2, $3, $4, NOW(), NOW())
            RETURNING
            id
            "#,
            i64::from(l1_batch_number.0),
            inscription_request_type,
            inscription_message,
            predicted_fee as i64,
        )
        .instrument("via_save_btc_inscriptions_request")
        .report_latency()
        .fetch_one(self.storage)
        .await?;

        Ok(record.id)
    }

    zksync_db_connection::bitcoin_sender_queries!("", &[u8], Txid::from_slice);
}
