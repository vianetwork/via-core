use anyhow::{ensure, Context};
use bitcoin::BlockHash;
use bitcoincore_rpc::json::GetBlockHeaderResult;

use super::BitcoinClient;
use crate::{
    indexer::MessageParser,
    traits::BitcoinOps,
    types::{FullInscriptionMessage, UpdateBridge, UpdateBridgeProposal},
};

impl BitcoinClient {
    /// Only a confirmed late or non-proposal transaction lets the reader skip this approval.
    /// Unavailable evidence must leave the checkpoint unchanged for the next scan.
    pub async fn bridge_proposal(
        &self,
        approval: &UpdateBridge,
    ) -> anyhow::Result<Option<UpdateBridgeProposal>> {
        self.checked_bridge_proposal(approval).await.with_context(|| {
            format!(
                "Cannot verify bridge proposal {} at Bitcoin block {} (normalized approval ID {})",
                approval.input.proposal_tx_id, approval.common.block_height, approval.common.tx_id
            )
        })
    }

    // A lookup by ID can return an unconfirmed proposal or one from a different branch.
    // Adapted from Via's canonical transaction and message reads (retry unknowns and reject late proposals).
    // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_btc_client/src/client/mod.rs#L52-L93
    async fn checked_bridge_proposal(
        &self,
        approval: &UpdateBridge,
    ) -> anyhow::Result<Option<UpdateBridgeProposal>> {
        let height = approval.common.block_height;
        let approval_hash = approval.common.block_hash.context("Missing approval block hash")?;
        let txid = approval.input.proposal_tx_id;
        let info = self.rpc.get_raw_transaction_info(&txid).await?;
        ensure!(info.txid == txid, "Bitcoin returned a different transaction for {txid}");
        let hash = info.blockhash.context("Proposal has no block inclusion")?;
        ensure!(
            info.in_active_chain != Some(false) && info.confirmations != Some(0),
            "Proposal is not confirmed in block {hash}"
        );
        let header = self.rpc.get_block_header_info(&hash).await?;
        ensure!(
            header.hash == hash && header.confirmations > 0,
            "Proposal block {hash} is not on the active chain"
        );
        let proposal_height = u32::try_from(header.height)?;
        let block = self.rpc.get_block_by_hash(&hash).await?;
        // The addresses live in the witness, which the transaction ID does not commit to.
        // Adapted from Via's checked_block (use the RPC header and rust-bitcoin's root check).
        // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_btc_client/src/traits.rs#L151-L164
        ensure!(
            block.block_hash() == hash
                && Some(block.header.prev_blockhash) == header.previous_block_hash
                && block.check_merkle_root()
                && block.check_witness_commitment(),
            "Invalid proposal block body for {hash}"
        );
        let (index, tx) = block
            .txdata
            .iter()
            .enumerate()
            .find(|(_, tx)| tx.compute_txid() == txid)
            .context("Proposal missing from the reported block")?;
        ensure!(tx.compute_wtxid() == info.hash, "Proposal witness differs from block {hash}");

        self.check_approval_branch((height, approval_hash), &header).await?;
        if proposal_height > height {
            tracing::warn!(%txid, proposal_height, height, "Bridge proposal arrived after approval");
            return Ok(None);
        }

        let messages = MessageParser::new(self.get_network()).parse_system_transaction(
            tx,
            proposal_height,
            None,
        );
        let Some(FullInscriptionMessage::UpdateBridgeProposal(mut proposal)) =
            messages.into_iter().next()
        else {
            return Ok(None);
        };
        proposal.common.block_hash = Some(hash);
        proposal.common.tx_index = Some(index);
        Ok(Some(proposal))
    }

    // Separate height lookups can both succeed across a fork and a switch back.
    // Adapted from Via's parent walk (follow only the later block back to the earlier height).
    // https://github.com/vianetwork/via-core/blob/22fdb5bf9fd695f1885da94737cbf38ad0d3a24d/core/lib/via_reorg/src/chain.rs#L75-L113
    async fn check_approval_branch(
        &self,
        approval: (u32, BlockHash),
        proposal: &GetBlockHeaderResult,
    ) -> anyhow::Result<()> {
        let inclusion = (u32::try_from(proposal.height)?, proposal.hash);
        let ((first, expected), (last, tip)) =
            if inclusion.0 > approval.0 { (approval, inclusion) } else { (inclusion, approval) };
        let mut ancestor = tip;
        for parent_height in (first..last).rev() {
            let child_height = parent_height + 1;
            let child = if child_height == inclusion.0 {
                proposal
            } else {
                &self.rpc.get_block_header_info(&ancestor).await?
            };
            ensure!(
                child.hash == ancestor
                    && child.height == child_height as usize
                    && child.confirmations > 0,
                "Invalid active header for {ancestor} at height {child_height}"
            );
            ancestor =
                child.previous_block_hash.context("Missing parent on bridge proposal path")?;
        }
        ensure!(ancestor == expected, "Bridge proposal and approval are on different branches");
        let canonical = self.rpc.get_block_hash(last.into()).await?;
        ensure!(canonical == tip, "Bitcoin block {tip} replaced by {canonical}");
        Ok(())
    }
}
