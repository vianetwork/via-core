# Reproduce the comparison

Run from the root of a fresh checkout. The two groups are self-contained Go tests. They use the standard library and
invented transactions. They do not connect to a node or read a wallet.

```sh
cd docs/research/isolated-settlement/experiments
export GOWORK=off GOPROXY=off GOTOOLCHAIN=local
go test -count=1 -v -run '^TestOneTransferThenSilence$' *.go
go test -count=1 -shuffle=497 *.go
(cd fees && go test -count=1 -shuffle=497 *.go)
```

The first command prints 15,519 and 5,980 sat for the transfer, then 33,578 and 24,039 sat including the later exit. The
other two run the full sets. Use `-v` to inspect the sensitivity tables. The experiments ran with Go 1.27.5. No
repository module, network dependency or Rust build is required.

## Follow one transfer

The earlier experiments used
[Via revision 873dda3](https://github.com/vianetwork/via-core/tree/873dda39724030cab09e5412495b4ac232f486e1). The source
reference for this note is
[Via revision 6113c46](https://github.com/vianetwork/via-core/tree/6113c46e4d3f70ce663bffb33e655523f886f661). The sender
and recovery code changed between these revisions. The tests preserve the fee rules and synthetic inputs under
discussion, without emulating either implementation end to end. Neither revision establishes what an operator runs. See
also [the evidence cases](evidence.md).

1. An existing account sends one 100,000 gas transaction at time zero. The
   [fee model](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/node/via_fee_model/src/lib.rs#L119-L145)
   spreads 5,000 vB at a pricing input of 10 sat/vB over 200 million gas. With a floor of 10 million L2 base units per
   gas, the credit is `100,000 × (10,000,000 + 5,000 × 10 × 10¹⁰ / 200,000,000) / 10¹⁰ = 125` sat. Of this, 100 comes
   from the floor and 25 from the Bitcoin term. Actual refunds, conversions and the cost of providing execution are
   separate questions.
2. The
   [base configuration](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/etc/env/base/chain.toml#L17-L72)
   allows 250 slots. The
   [state keeper](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/node/via_state_keeper/src/seal_criteria/mod.rs#L225-L251)
   skips empty batches and checks elapsed time. The fixture treats the deadline as an exact event. Real polling can be
   later. Opening a fast L2 block gives no Bitcoin finality.
3. The
   [sender](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/node/via_btc_sender/src/aggregator.rs#L38-L147)
   checks data availability (DA) for the batch and proof. The
   [request loop](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/node/via_btc_sender/src/btc_inscription_aggregator.rs#L55-L105)
   creates requests per batch. A publication identifies batch data on Celestia. A later proof reference points back to
   the publication. Each uses a Bitcoin commit and reveal.
4. [Verifiers](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/via_verifier/node/via_zk_verifier/src/lib.rs#L336-L382)
   retrieve the referenced evidence and check the proof. In the example two agreeing votes, each a separate pair, are
   enough for
   [finalization](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/lib/dal/src/via_votes_dal.rs#L71-L130).
   A completed negative verdict and unavailable evidence have different meanings.
5. The
   [withdrawal coordinator](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/via_verifier/node/via_verifier_coordinator/src/sessions/withdrawal.rs#L162-L210)
   starts from finalized work. The modeled payout uses
   [one input and one recipient](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/via_verifier/lib/via_musig2/src/fee.rs#L12-L40).
   The
   [size constants](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/via_verifier/lib/via_musig2/src/constants.rs#L11-L24)
   give `10 + (2 + 41 + 65) + 2 × 34 + 68 = 254`. The 2,540 sat quote is separate from the withdrawal's settlement
   round. The second arrival models only the need for that round. Its execution credit and actual payout remain unknown.

[The lifecycle test](experiments/lifecycle_test.go) assumes immediate execution and proof readiness, instant DA,
[one outstanding pair](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/etc/env/base/via_btc_sender.toml#L3-L19),
a ten-second sender delay and blocks at minutes 5, 15, 25 and so on. Every pair makes the next eligible block. The model
counts a vote at first inclusion. It omits network failures and additional maturity delays.

| Seal timer   | Seal after arrival | Publication | Proof reference | Final vote |
| ------------ | -----------------: | ----------: | --------------: | ---------: |
| Five seconds |                5 s |       5 min |          15 min |     25 min |
| Four hours   |           14,400 s |     245 min |         255 min |    265 min |

Waiting adds 14,395 seconds to sealing and 240 minutes to the final vote in this block schedule. The combined record
would first become visible **after** both references exist. Its delay is unknown. The fixture makes no claim that the
candidate preserves this timeline.

## Separate size from price

The [one-input pair model](experiments/model_test.go) uses the
[fee calculator](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/lib/via_btc_client/src/inscriber/fee.rs#L56-L118).
At a fixed paid rate of 10, the commit estimate is `157 × 10 = 1,570` sat. The
[commit calculation](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/lib/via_btc_client/src/inscriber/mod.rs#L345-L380)
moves 314 to the
[reveal](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/lib/via_btc_client/src/inscriber/mod.rs#L571-L585).
For a script of `s` bytes with no other pending pair, the reveal costs `floor(1.05 × (176 + floor(s / 4)) × 10) + 314`.
The commit pays 1,256. Count the transfer between the two transactions once.

| Pair        | Script bytes | Commit + reveal (sat) | Pair fee (sat) | Pre-shift estimate + reveal (sat) |
| ----------- | -----------: | --------------------: | -------------: | --------------------------------: |
| Publication |          250 |         1,256 + 2,813 |          4,069 |                             4,383 |
| Proof       |          210 |         1,256 + 2,708 |          3,964 |                             4,278 |
| Each vote   |          124 |         1,256 + 2,487 |          3,743 |                             4,057 |

The
[manager's sum](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/core/lib/via_btc_client/src/inscriber/manager.rs#L58-L66)
uses the pre-shift value. Applying that sum four times gives 16,775 sat. The eight synthetic transactions spend 15,519
sat. Correcting the record changes no miner payment. A separate 400-byte script in the
[fee fixtures](experiments/fees/fees_test.go) explains the distinct 4,782 versus 4,468 example.

[The size test](experiments/sizes_test.go) uses
[Bitcoin weight units](https://github.com/bitcoin/bips/blob/master/bip-0141.mediawiki) and rounds each transaction up
separately. For a 108-byte wallet witness it estimates 1,494 vB across eight transactions. The proposal budgets 154
bytes in one 276-vB transaction. Two 40-byte votes take 161 vB each.

- **Bytes only.** At exactly 10 sat/vB on both layouts the cost is 14,940 versus 5,980 sat. This isolates 8,960 sat of
  the modeled difference. Witness length can move the first estimate to 1,496 vB.
- **Fee rules.** The pair formula above adds the other 579 sat relative to 14,940. Keeping a node estimate of 10 and
  applying a one-unit sender buffer gives a different case at 11 paid, totaling 17,069 sat. The pricing input can
  separately scale to 8. Never mix these denominators.

No transaction was serialized or relayed. Validate actual weight, rounding, authorization and relay before treating any
of these sizes as achievable.

## Repeat the accounting after a restart or reorg

Run `(cd fees && go test -count=1 -v -run '^TestRoundAcrossRestartAndFork$' *.go)`. The
[round replay](experiments/fees/round_test.go) uses invented block identities and decoded previous outputs. Reading the
same evidence in reverse order with overlaps must keep the original 15,519 sat. Replacing the branch from the proof
reveal onward leaves 5,325 active, including a 1,256 sat unallocated commit. The detached 10,194 stays visible outside
the active total. The round is incomplete. Re-inclusion restores 15,519 exactly once.

This tests a fresh reduction of supplied evidence. It does not exercise Rust recovery, database durability or chain
discovery. A missing input makes a fee unknown. A replacement attempt is not another payment until there is independent
evidence of additional confirmed spend. See [the fee evidence cases](experiments/fees/reconcile_test.go),
[credit and refund checks](experiments/fees/coverage_test.go) and [cohort checks](experiments/fees/cohorts_test.go).

## Evidence for production comparisons

Keep the following evidence classes separate in every report.

| Evidence                   | Record before comparing                                                                                                                                                    |
| -------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Synthetic model            | Formula, workload, assumptions, units and changed guarantees. This is the only class supplied here.                                                                        |
| Replay of a deployed build | Image digest or revision, effective settings, captured inputs and deterministic replay conditions. Identify any missing service or reconstructed field.                    |
| Production measurements    | Network and time window, deployed builds, effective configuration, matched workload and fee market, receipts and resource counters for both paths. Describe sampling gaps. |

For a spending claim, reconcile each active input less outputs against independently sourced previous outputs and wallet
roles under [#491](https://github.com/vianetwork/via-core/issues/491). Compare settled L2 credits and attributable costs
for the same batches under [#492](https://github.com/vianetwork/via-core/issues/492). State whether the denominator
includes votes, exits, proving, DA and idle costs. An earlier prototype and a repository default cannot substitute for a
deployed baseline.

For a performance claim, hold inputs, hardware, process boundaries, concurrency, cache state and build settings
constant. Report elapsed time, CPU time and hardware cycles separately. Record peak resident memory independently of
allocations per operation and retained backing arrays. Include the cost of decoding, sorting, retries and recovery when
the service performs them. Keep operational evidence private. Without comparable measurements, production savings remain
unknown.
