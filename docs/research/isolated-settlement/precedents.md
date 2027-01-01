# How other systems pay for quiet periods

Some operators have reported losses. Others recover posting costs but still pay substantial fixed bills. These accounts
have different periods and cost boundaries. None establishes a sustainable margin for a single Via transfer.
[The comparison](README.md) assumes no future fee income.

## Where the shortfall went

- **Starknet.** Its [April 2024 account](https://community.starknet.io/t/starknet-costs-and-fees/113853) reports more
  than 8 ETH lost per day during the first week after the upgrade, with fees covering less than a fifth of L1 costs. The
  last five days in that report averaged less than 1.5 ETH of daily losses. Cloud costs were excluded. The useful
  distinction is between per-block work and proof verification shared by a group of blocks.
- **Arbitrum Nova.** A
  [cost-cap proposal](https://forum.arbitrum.foundation/t/constitutional-aip-remove-cost-cap-on-arbitrum-nova/29332)
  describes a shortfall borne by the Foundation. A later
  [minimization proposal](https://forum.arbitrum.foundation/t/constitutional-aip-minimize-arbitrum-nova/30880) reports
  fees offsetting roughly $11,000 of annual batch posting alongside infrastructure and contract expenses. Treat its
  proposed future costs as a forecast. The
  [migration FAQ](https://forum.arbitrum.foundation/t/minimizing-arbitrum-nova-faqs/30955) also shows how much support a
  change of service can require.
- **Public Goods Network.** Compare the
  [operating cost discussion](https://gov.gitcoin.co/t/pgn-technical-transparency-and-the-path-forward/17304), the
  [wind-down decision](https://gov.gitcoin.co/t/announcing-the-spin-down-of-pgn-eol-june-2024/17430) and the
  [later retrospective](https://gov.gitcoin.co/t/public-goods-network-retrospective-recommendation-discussion/18772).
  Cheaper DA changed the economics. Maintaining a network still required engineering, funding and demand. A gross
  provider invoice cannot by itself establish the amount of an operating loss.
- **Taiko and other Ethereum rollups.**
  [The proposer study](https://ethresear.ch/t/understanding-based-rollups-pga-challenges-total-anarchy-and-potential-solutions/21320)
  includes competitive proposing and proving costs.
  [Galaxy's historical comparison](https://www.galaxy.com/insights/research/ethereum-150-days-after-dencun) also shows
  periods of positive margins over L1 expenses. Neither is an audited operating statement.
  [Botanix's account](https://botanixlabs.com/blog/winding-down-botanix-what-we-built-and-why-we-re-stopping) is useful
  for planning a wind-down, without a verified per-transfer margin.

## Mechanisms worth testing

| Sources                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | Lesson for the last customer                                                                                                                                                             |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Arbitrum fees](https://docs.arbitrum.io/how-arbitrum-works/deep-dives/gas-and-fees), [Nitro pricing](https://github.com/OffchainLabs/nitro/blob/b72783f5a8cccaf59884d78a1b1c1c0a073fa631/arbos/l1pricing/l1pricing.go) and [poster](https://github.com/OffchainLabs/nitro/blob/b72783f5a8cccaf59884d78a1b1c1c0a073fa631/arbnode/batch_poster.go#L1618-L1619)                                                                                                                                                                                                                               | Track estimated receipts and realized posting costs separately. Adjusting later prices cannot collect from a customer who never arrives.                                                 |
| [OP Stack costs](https://docs.optimism.io/use-cases/tune-batcher-costs), [posting limits](https://docs.optimism.io/chain-operators/guides/configuration/batcher), [transaction states](https://docs.optimism.io/op-stack/transactions/transaction-flow) and [deposits](https://docs.optimism.io/use-cases/implement-a-custom-deposit-flow)                                                                                                                                                                                                                                                  | Separate an early receipt, data publication and finality. A deposit accepted on the parent chain can already create work. A poster deadline does not set the time of mining.             |
| [ZKsync Era](https://docs.zksync.io/zksync-protocol/era-vm/transactions/fee-model/how-l2-gas-price-works), [long-batch timestamp change](https://github.com/matter-labs/zksync-era/pull/3398) and [ZKsync OS configuration](https://github.com/matter-labs/zksync-os-server/blob/a7bc54798ac4eafcfb062a5071d59a04ca836eb2/node/bin/src/config/mod.rs#L1436-L1450)                                                                                                                                                                                                                           | Spreading overhead depends on realized utilization. Test the first block after a long pause and the original deadline after a restart on either engine.                                  |
| [Citrea fee model](https://docs.citrea.xyz/advanced/fee-model) and [commitments](https://github.com/chainwayxyz/citrea/blob/f11527f94344d5dc4576ccb9589d5713fb8f7238/docs/sequencer-commitment.md), [Alpen lifecycle](https://docs.alpen.org/how-alpen-works/transaction-lifecycle) and [checkpoint fields](https://github.com/alpenlabs/asm/blob/b1e10e66c4b6744493f6fff5b271ec3ae65d2794/crates/subprotocols/checkpoint/types/ssz/payload.ssz)                                                                                                                                            | Price data and execution separately. A range amortizes a fixed record only when it contains more work. Include the price of retaining every referenced item.                             |
| [BOB transaction flow](https://docs.gobob.xyz/docs/bob-chain/transactions), [Hemi miner](https://github.com/hemilabs/heminetwork/blob/8ae24281757011562d596cfa7d2afa982138d138/cmd/popmd/README.md), [Stacks signers](https://docs.stacks.co/learn/block-production/signing) and [sBTC deposits](https://docs.stacks.co/learn/sbtc/sbtc-operations/deposit)                                                                                                                                                                                                                                 | Trace which chain orders an action, which actor pays for a commitment and when signers can act. A different payer or settlement layer changes the comparison.                            |
| [Lightning sweeper](https://github.com/lightningnetwork/lnd/blob/72260f13c613d2988460bea08ecdf7208531e024/sweep/README.md), [Loop selection](https://github.com/lightninglabs/loop/blob/v0.36.1-beta/sweepbatcher/greedy_batch_selection.go#L307-L345), [Taproot Assets planter](https://github.com/lightninglabs/taproot-assets/blob/3472f9e31d2b5d3c3007b8580582fa7a805c9075/tapgarden/planter.go#L2996-L2997) and [BTCPay payout processor](https://github.com/btcpayserver/btcpayserver/blob/v2.5.1/BTCPayServer/PayoutProcessors/OnChain/OnChainAutomatedPayoutProcessor.cs#L115-L117) | Deadlines, funding limits, explicit finalization and payment thresholds serve different goals. Test an approved payout below the threshold with no later requests.                       |
| [Arkade triggers](https://github.com/arkade-os/arkd/blob/1a52d061f0dea3599fadacc3cf408a45ab600f01/internal/core/domain/batchtrigger/README.md) and [renewal](https://docs.arkadeos.com/wallets/advanced/renewal), [Second lifetime](https://second.tech/docs/learn/lifetime), [Liquid refresh](https://help.blockstream.com/liquid-network/faqs/how-does-the-liquid-federations-multisig-work) and [Spark exits](https://docs.spark.money/learn/sovereignty)                                                                                                                                | Silence can still require renewal, saved state or a timely exit. Liquid describes an automatic spend after 1,008 blocks. A sequencer receipt alone gives no equivalent exit transaction. |
| [ZKsync Lite claims](https://forum.zknation.io/t/zksync-lite-claim-contract-transition-to-governance/982) and [sBTC withdrawal timing](https://docs.stacks.co/learn/sbtc/sbtc-operations/deposit-vs-withdrawal-times)                                                                                                                                                                                                                                                                                                                                                                       | Ask who can claim after the operator stops, what evidence the user must hold and who still has to sign. A claim contract on another chain cannot be assumed on Bitcoin.                  |

## Bitcoin and shared settlement

- [Bitcoin Core 32 estimation](https://github.com/bitcoin/bitcoin/blob/v32.0/src/policy/fees/estimator_man.cpp),
  [the estimator change](https://github.com/bitcoin/bitcoin/pull/34075) and
  [the RPC](https://bitcoincore.org/en/doc/32.0.0/rpc/util/estimatesmartfee/) inform fee selection.
  [Coin selection](https://github.com/bitcoin/bitcoin/blob/v32.0/src/wallet/coinselection.cpp) and
  [CoinGrinder](https://github.com/bitcoin/bitcoin/pull/27877) address input choice. These are separate from
  [package policy](https://github.com/bitcoin/bitcoin/blob/v32.0/doc/policy/packages.md) and
  [data-carrier policy](https://github.com/bitcoin/bitcoin/blob/v30.0/doc/release-notes.md). Test actual serialized
  weight, local policy, miner acceptance and confirmation separately. A relay default is no guarantee of inclusion.
- [Bitcoin's fee definition](https://developer.bitcoin.org/devguide/transactions.html),
  [previous outputs](https://bitcoincore.org/en/doc/31.0.0/rpc/blockchain/getblock/) and
  [removed wallet transactions](https://bitcoincore.org/en/doc/31.0.0/rpc/wallet/listsinceblock/) motivate the
  [fee replay](experiments/fees/round_test.go). Preserve active and detached evidence independently. A height alone is
  insufficient to identify a branch.
- [Timestamping versus publication](https://petertodd.org/2014/setting-the-record-proof-of-publication) explains why an
  inclusion path held by one party cannot establish a globally discoverable order. Suppose a direct fallback finalizes,
  then a private receipt for an earlier block reappears. Readers must not retroactively choose different histories.
  [Rootstock merged mining](https://dev.rootstock.io/concepts/foundations/merged-mining/) provides a different ordering
  dependency. Test its availability, fixed node bill and fallback before claiming a saving.
- In the [outside-service sensitivity](experiments/isolated_test.go), an invented 745,000 sat per year plus 208.90872
  sat-equivalent per action costs about 747,507 for twelve actions. Direct separate messages cost 186,228 and compact
  records cost 71,760. An outage during a fee spike can require more cash than an average success rate suggests. These
  are hypothetical prices.

## Data, proof and standby

[Celestia gas estimation](https://github.com/celestiaorg/celestia-app/blob/135a4f546f4865b6a3b09825a5957be7ead9e3ba/x/blob/types/payforblob.go#L176),
[the gas tests](https://github.com/celestiaorg/celestia-app/blob/135a4f546f4865b6a3b09825a5957be7ead9e3ba/x/blob/types/estimate_gas_test.go#L23)
and
[share sizes](https://github.com/celestiaorg/go-square/blob/672bcaf436a5ff0a5cb9f047e25798559f8040e0/share/consts.go#L64)
distinguish per-submission overhead from per-blob and per-share costs. [CIP-34](https://cips.celestia.org/cip-034.html)
and the
[node window](https://github.com/celestiaorg/celestia-node/blob/3c0bc4ca3c8544c9787998ee325b26d05a3a0c0c/share/availability/window.go#L13-L15)
describe a 169-hour minimum. Nodes may retain data longer. The
[retrievability guide](https://docs.celestia.org/learn/celestia-101/retrievability/) explains why a long-lived
application needs its own recovery plan. Check the returned bytes against the original commitment, persist the evidence
before voting and rehearse recovery from a clean reader. A second copy without a discoverable identifier cannot do that
job. [Blobstream](https://docs.celestia.org/learn/blobstream/) and
[EigenDA recency rules](https://github.com/Layr-Labs/eigenda/blob/bfa451e1aaa5eb53ec250758054bbc3267e66208/docs/spec/src/integration/spec/6-secure-integration.md#L122-L153)
have their own verification and retention assumptions.

[Starknet SHARP](https://docs.starknet.io/learn/protocol/sharp) shows sharing proof costs across Cairo workloads. For
Via, compare the cost of one cold job with an always-on worker. Include wake-up time, intermediate steps, billed disk,
the final compression stage and failed jobs.
[Worker cooldown](https://keda.sh/docs/2.21/reference/scaledobject-spec/#cooldownperiod), an
[Era compressor change](https://github.com/matter-labs/zksync-era/pull/3476) and
[Airbender](https://github.com/matter-labs/zksync-airbender-prover) are candidates for separate measurements. Confirm
the active proof mode, provider billing and compatible verifier before assigning savings. An always-on Bitcoin index is
another possible expense. [Core's index constraints](https://github.com/bitcoin/bitcoin/blob/v32.0/src/init.cpp) matter
if a node requires both full transaction lookup and pruning.

## Lessons outside rollups

- [Kafka producer batching](https://github.com/apache/kafka/blob/4.0.0/clients/src/main/java/org/apache/kafka/clients/producer/ProducerConfig.java#L145-L156),
  [TCP's small-packet rule](https://www.rfc-editor.org/rfc/rfc896) and
  [PostgreSQL commit delay](https://www.postgresql.org/docs/current/runtime-config-wal.html#GUC-COMMIT-DELAY) motivate
  varying the waiting budget and checking whether more work can actually join. A fixed fee for one request does not
  disappear with time.
  [Queue redelivery](https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/standard-queues-at-least-once-delivery.html)
  motivates a replay after a crash between send and acknowledgment.
- [FedACH schedules](https://www.frbservices.org/resources/resource-centers/same-day-ach-resource-center/fedach-processing-schedule/)
  distinguish a submission window from settlement.
  [CHAPS liquidity saving](https://www.bankofengland.co.uk/-/media/boe/files/payments/liquidity-saving-mechanism-user-guide.pdf)
  requires offsetting payments. A lone customer supplies none.
  [BIS principles](https://www.bis.org/committees/cpmi/pfmi/overview) help separate liquidity, operational continuity
  and settlement risk.
- [TigerBeetle pending transfers](https://docs.tigerbeetle.com/coding/two-phase-transfers/) illustrate reserve, post and
  release. [Adyen reconciliation](https://docs.adyen.com/reporting/invoice-reconciliation/),
  [Stripe billing thresholds](https://docs.stripe.com/billing/subscriptions/usage-based/thresholds) and
  [AWS billing](https://docs.aws.amazon.com/awsaccountbilling/latest/aboutv2/getting-viewing-bill.html) distinguish an
  estimate or invoice trigger from actual payment. Use these as design analogies without inferring regulatory
  compliance.
