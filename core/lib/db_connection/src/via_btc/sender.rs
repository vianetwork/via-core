// Each database compiles the same sender operations against its own schema.
// The sequencer stores raw Bitcoin hashes, the verifier stores displayed transaction IDs.
#[macro_export]
macro_rules! bitcoin_sender_queries {
    ($join:literal, $key:ty, $parse:path) => {
        /// A saved attempt takes priority over new work, including after a restart.
        pub async fn pending_requests(&mut self, limit: i64) -> $crate::error::DalResult<Vec<ViaBtcInscriptionRequest>> {
            let requests = sqlx::query_as!(
                ViaBtcInscriptionRequest,
                r#"
                SELECT r.id, r.request_type, r.inscription_message, r.predicted_fee,
                       r.confirmed_inscriptions_request_history_id, r.created_at, r.updated_at
                FROM via_btc_inscriptions_request r "# + $join + r#"
                WHERE r.confirmed_inscriptions_request_history_id IS NULL
                ORDER BY EXISTS (
                    SELECT 1 FROM via_btc_inscriptions_request_history h WHERE h.inscription_request_id = r.id
                ) DESC, r.id
                LIMIT $1
                "#,
                limit
            )
            .instrument("pending_requests")
            .fetch_all(self.storage)
            .await?;
            Ok(requests)
        }

        pub async fn next_inscription(
            &mut self,
        ) -> anyhow::Result<Option<(ViaBtcInscriptionRequest, Option<ViaBtcInscriptionRequestHistory>)>> {
            let Some(request) = self.pending_requests(1).await?.pop() else {
                return Ok(None);
            };
            let history = self.saved_inscription(request.id).await?;
            Ok(Some((request, history)))
        }

        pub async fn saved_inscription(
            &mut self,
            request_id: i64,
        ) -> anyhow::Result<Option<ViaBtcInscriptionRequestHistory>> {
            let mut rows = sqlx::query!(
                r#"
                SELECT id, commit_tx_id, reveal_tx_id, signed_commit_tx, signed_reveal_tx,
                       actual_fees, sent_at_block, confirmed_at, created_at
                FROM via_btc_inscriptions_request_history
                WHERE inscription_request_id = $1
                LIMIT 2
                "#,
                request_id
            )
            .instrument("saved_inscription")
            .fetch_all(self.storage)
            .await?;
            // An earlier attempt could still confirm. Never guess which pair to publish.
            anyhow::ensure!(rows.len() <= 1, "Multiple saved pairs for request {request_id}. Reconcile before sending.");
            let Some(row) = rows.pop() else { return Ok(None) };
            Ok(Some(ViaBtcInscriptionRequestHistory {
                id: row.id,
                inscription_request_id: request_id,
                commit_tx_id: $parse(&row.commit_tx_id)?,
                reveal_tx_id: $parse(&row.reveal_tx_id)?,
                signed_commit_tx: row.signed_commit_tx,
                signed_reveal_tx: row.signed_reveal_tx,
                actual_fees: row.actual_fees,
                sent_at_block: row.sent_at_block,
                confirmed_at: row.confirmed_at,
                created_at: row.created_at,
            }))
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn insert_inscription_request_history(
            &mut self,
            commit: $key,
            reveal: $key,
            request_id: i64,
            signed_commit: &[u8],
            signed_reveal: &[u8],
            fees: i64,
            height: i64,
        ) -> $crate::error::DalResult<i64> {
            sqlx::query_scalar!(
                r#"
                INSERT INTO via_btc_inscriptions_request_history (
                    commit_tx_id, reveal_tx_id, inscription_request_id, signed_commit_tx,
                    signed_reveal_tx, actual_fees, sent_at_block, created_at, updated_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), NOW())
                RETURNING id
                "#,
                commit, reveal, request_id, signed_commit, signed_reveal, fees, height
            )
            .instrument("insert_inscription_request_history")
            .fetch_one(self.storage)
            .await
        }

        /// Record the matching pair and its request together, once.
        pub async fn confirm_inscription(&mut self, request_id: i64, history_id: i64) -> $crate::error::DalResult<bool> {
            let result = sqlx::query!(
                r#"
                WITH confirmed AS (
                    UPDATE via_btc_inscriptions_request r
                    SET updated_at = NOW(), confirmed_inscriptions_request_history_id = $2
                    WHERE r.id = $1 AND r.confirmed_inscriptions_request_history_id IS NULL
                      AND EXISTS (SELECT 1 FROM via_btc_inscriptions_request_history h
                                  WHERE h.inscription_request_id = r.id AND h.id = $2)
                    RETURNING r.id
                )
                UPDATE via_btc_inscriptions_request_history h
                SET updated_at = NOW(), confirmed_at = NOW()
                FROM confirmed WHERE h.id = $2 AND h.inscription_request_id = confirmed.id
                "#,
                request_id,
                history_id
            )
            .instrument("confirm_inscription")
            .execute(self.storage)
            .await?;
            Ok(result.rows_affected() == 1)
        }
    };
}
