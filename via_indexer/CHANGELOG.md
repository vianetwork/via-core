# Changelog

## [2.1.0](https://github.com/vianetwork/via-core/compare/via_indexer-v2.0.0...via_indexer-v2.1.0) (2027-01-01)


### Features

* **via-reorg:** act only on Bitcoin blocks with real work above them ([#501](https://github.com/vianetwork/via-core/issues/501)) ([72a6262](https://github.com/vianetwork/via-core/commit/72a626290dfe5a9ebf0c27afad36a09b88a35917))

## [2.0.0](https://github.com/vianetwork/via-core/compare/via_indexer-v1.1.0...via_indexer-v2.0.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* **via-btc:** preserve payment history and retry saved inscriptions ([#478](https://github.com/vianetwork/via-core/issues/478))

### Features

* **via-verifier:** implement the durable withdrawal lifecycle ([666dc9e](https://github.com/vianetwork/via-core/commit/666dc9e8124502dbbbd109ea3a18712d51db68a8))


### Bug Fixes

* **via-btc:** preserve payment history and retry saved inscriptions ([#478](https://github.com/vianetwork/via-core/issues/478)) ([123d77d](https://github.com/vianetwork/via-core/commit/123d77d7d34ac69ac4c43d06080fb87f164b2f47))
* **via-indexer:** repair payment history after verified Bitcoin forks ([#493](https://github.com/vianetwork/via-core/issues/493)) ([949e0b9](https://github.com/vianetwork/via-core/commit/949e0b9cf63926ded71aff4c911c1112b8541367))

## [1.1.0](https://github.com/vianetwork/via-core/compare/via_indexer-v1.0.0...via_indexer-v1.1.0) (2025-12-05)


### Features

* add system wallet message processor ([ed1b5a1](https://github.com/vianetwork/via-core/commit/ed1b5a16fed90f08e41e2eff24ade2955d1186e3))
* **via_btc_watch:** moving the state init from the node btc watch to node init module ([0b80d25](https://github.com/vianetwork/via-core/commit/0b80d25ffa9a6c0fdd6eee7c2f55b484e90b844b))
* **via_indexer:** update the logic to index the withdrawals ([9d5e821](https://github.com/vianetwork/via-core/commit/9d5e821f6674adbf11e13a942117b53c5b9355f6))


### Bug Fixes

* delete soft reorg ([e16cf06](https://github.com/vianetwork/via-core/commit/e16cf061fcd7817602acf5f3d4a0ac117f3ab9a5))
* resovle missing DA secrets ([9d9b3ca](https://github.com/vianetwork/via-core/commit/9d9b3ca5b7c7766998b1839e65521d23f044ea26))
