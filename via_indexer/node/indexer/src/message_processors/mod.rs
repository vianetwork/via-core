pub(crate) use deposit::L1ToL2MessageProcessor;
pub(crate) use system_wallet::SystemWalletProcessor;
use via_btc_client::types::FullInscriptionMessage;
use via_indexer_dal::{Connection, Indexer};
pub(crate) use withdrawal::WithdrawalProcessor;

mod deposit;
mod system_wallet;
mod withdrawal;

#[async_trait::async_trait]
pub(super) trait MessageProcessor: 'static + std::fmt::Debug + Send + Sync {
    /// Writes share the scan transaction with the wallet changes and checkpoint.
    async fn process_messages(
        &self,
        storage: &mut Connection<'_, Indexer>,
        msgs: &[FullInscriptionMessage],
    ) -> anyhow::Result<()>;
}
