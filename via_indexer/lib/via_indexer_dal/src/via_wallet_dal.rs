use std::collections::HashMap;

use zksync_db_connection::{
    connection::Connection,
    error::DalResult,
    instrument::{InstrumentExt, Instrumented},
};
use zksync_types::via_wallet::SystemWalletsDetails;

use crate::Indexer;

pub struct ViaWalletDal<'c, 'a> {
    pub(crate) storage: &'c mut Connection<'a, Indexer>,
}

// jscpd:ignore-start Indexer DB uses separate DbMarker and sqlx data: Core DAL unusable.

// Rows in a scan share a timestamp, so created_at cannot identify the last update.
// Adapted from main node ViaWalletDal (check borrowed lists and order by height, then row ID).
// https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/lib/dal/src/via_wallet_dal.rs#L12-L90
impl ViaWalletDal<'_, '_> {
    /// Inserts a new set of wallets.
    pub async fn insert_wallets(
        &mut self,
        wallets_details: &SystemWalletsDetails,
        l1_block_number: i64,
    ) -> DalResult<()> {
        let mut transaction = self.storage.start_transaction().await?;

        for (role, role_info) in &wallets_details.0 {
            // An empty list would be stored as an address the next scan cannot read.
            if role_info.addresses.is_empty() {
                return Err(Instrumented::new("insert_wallet").arg_error(
                    "addresses",
                    anyhow::anyhow!("No addresses for {role} at Bitcoin block {l1_block_number}"),
                ));
            }
            let addresses_str = role_info
                .addresses
                .iter()
                .map(|addr| addr.to_string())
                .collect::<Vec<_>>()
                .join(",");

            sqlx::query!(
                r#"
                INSERT INTO
                via_wallets (role, address, tx_hash, l1_block_number)
                VALUES
                ($1, $2, $3, $4)
                ON CONFLICT (tx_hash, address, role) DO NOTHING
                "#,
                role.to_string(),
                addresses_str,
                role_info.txid.to_string(),
                l1_block_number,
            )
            .instrument("insert_wallet")
            .report_latency()
            .execute(&mut transaction)
            .await?;
        }

        transaction.commit().await?;
        Ok(())
    }

    /// Fetch the system wallets valid after `l1_block_number` from the DB (raw data).
    pub async fn get_system_wallets_raw(
        &mut self,
        l1_block_number: i64,
    ) -> DalResult<Option<HashMap<String, String>>> {
        let rows = sqlx::query!(
            r#"
            SELECT DISTINCT
            ON (ROLE)
                ROLE,
                ADDRESS
            FROM
                VIA_WALLETS
            WHERE
                L1_BLOCK_NUMBER <= $1
            ORDER BY
                ROLE,
                L1_BLOCK_NUMBER DESC,
                ID DESC
            "#,
            l1_block_number
        )
        .instrument("get_system_wallets_raw")
        .report_latency()
        .fetch_all(self.storage)
        .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let mut wallets = HashMap::new();
        for row in rows {
            wallets.insert(row.role, row.address);
        }

        Ok(Some(wallets))
    }

    pub async fn delete_wallets(&mut self) -> DalResult<()> {
        sqlx::query!(
            r#"
            DELETE FROM via_wallets
            "#,
        )
        .instrument("delete_wallets")
        .execute(self.storage)
        .await?;

        Ok(())
    }
}
// jscpd:ignore-end
