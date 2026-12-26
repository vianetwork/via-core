# Via Network: Bitcoin layer 2 solution

[![Banner](viaBanner.png)](https://onvia.org/)

Via is a Bitcoin layer 2 solution that leverages Bitcoin's security while enhancing it's scalability. By utilizing the
modular [ZK Stack](https://docs.zksync.io/zk-stack) framework, the Via network provides an EVM-compatible execution
environment, allowing developers to deploy and execute smart contracts while ensuring transaction integrity through
Zero-Knowledge (ZK) Proofs.

As a Bitcoin rollup with a dedicated Verifier Network serving as the settlement layer, Via extends Bitcoin's
capabilities by introducing a scalable execution layer where transactions are processed efficiently before being
finalized. While the transaction data is published to [Celestia](https://celestia.org/), validity proofs verified on the
Via's Verifier Network ensure correctness and security. Unlike fully decentralized sovereign rollups, Via's Verifier
Network is currently permissioned, relying on a designated set of nodes for verification and settlement rather than the
open participation, making it a permissioned Sovereign Rollup.

This architecture is designed for the MVP, and we plan to make the network more trust-minimized and open to participants
in the future.

## Knowledge Index

The following questions are addressed in the resources below:

| Question                                                | Resource                                           |
| ------------------------------------------------------- | -------------------------------------------------- |
| Via Protocol Guides                                     | [guides](docs/via_guides/)                         |
| How do I set up and run Via locally?                    | [development.md](docs/via_guides/development.md)   |
| What is the logical project structure and architecture? | [architecture.md](docs/via_guides/architecture.md) |
| What Is the Data Flow in the Via Protocol?              | [data-flow.md](docs/via_guides/data-flow.md)       |
| How do Bitcoin deposits and payout signing work?        | [bridging.md](docs/via_guides/bridging.md)         |
| What do the Bitcoin deposit terms mean?                 | [Domain glossary](GLOSSARY.md)                     |
| Why were consequential architectural decisions made?    | [Architecture decision records](docs/adr/)         |
| Where can I find protocol specs?                        | Ping Via Team Members                              |
| Where can I find developer docs?                        | Ping Via Team Members                              |

## High Level Overview

![High Level Architecture](viaArchitecture.png)

Via Core contains these components.

- Sequencer
- Proposer
- Prover
- Prover Gateway
- Verifier Network Node

Via binaries in [`core/bin`](core/bin/) use the `via_` prefix. For example, [`via_server`](core/bin/via_server/) runs
the sequencer and proposer.

Prover and Prover Gateway related code is in the directory `/prover`.

Verifier Network Node implementation can be found in the `/via_verifier` directory.

## Branches

- `main` is the default branch. The deployment repositories control rollout.
- Development branches such as `feat/<name>` and `fix/<name>` target `main` through pull requests.
- Release branches use `release/<version>`.

## Keeping Via code portable

Via uses its own binaries and the `via_` prefix for components and files that sit alongside inherited zkSync Era code.
For example, [via_transactions_dal.rs](core/lib/dal/src/via_transactions_dal.rs) holds Via queries in the shared
database crate. Keeping Via behavior together limits merge conflicts and makes it easier to carry across a re-fork.

Use a pull request with the `upstream-sync` scope to bring in selected upstream changes. Never rebase or force-push
`main`. See [Refork target and upstream direction](docs/research/refork-target-and-upstream-direction.md) for why Via no
longer tracks Era `main` and what a future move to ZKsync OS would require.

## Disclaimer

The Via Protocol is under development and has not been audited yet. Please use the project or code of the project at
your own risk.
