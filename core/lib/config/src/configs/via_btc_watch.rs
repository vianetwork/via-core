use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Total L1 blocks to process at a time.
pub const L1_BLOCKS_CHUNK: u32 = 50;

/// Configuration for the Bitcoin watch crate.
#[derive(Debug, Deserialize, Default, Serialize, Clone, PartialEq)]
pub struct ViaBtcWatchConfig {
    /// Service interval in milliseconds.
    pub poll_interval: u64,

    /// Blocks required above every block this node acts on. The history indexer follows the tip.
    /// Testnet4 ignores this number and requires two blocks with real work.
    pub block_confirmations: u32,

    /// A node restart can only assert its existing checkpoint. History ignores this height.
    pub start_l1_block_number: u32,

    /// History replaces all indexed rows from bootstrap on every start while enabled.
    /// A node cannot move its checkpoint without verifying the branch.
    pub restart_indexing: bool,
}

impl ViaBtcWatchConfig {
    /// Converts `self.poll_interval` into `Duration`.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval)
    }
}

impl ViaBtcWatchConfig {
    /// Creates a mock configuration object suitable for unit tests.
    /// Values inside match the config used for localhost development.
    pub fn for_tests() -> Self {
        Self {
            poll_interval: 1000,
            block_confirmations: 0,
            start_l1_block_number: 1,
            restart_indexing: false,
        }
    }
}
