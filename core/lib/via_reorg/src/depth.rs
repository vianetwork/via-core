const MINIMUM_DIFFICULTY_BITS: u32 = 0x1d00_ffff;
const DIFFICULTY_PERIOD: u32 = 2016;

/// How much Bitcoin must build on a block before Via acts on it.
///
/// Testnet4 accepts a block at minimum difficulty once 20 minutes pass without another.
/// Such a block costs almost nothing, so one real block can replace a long run of them.
/// Security grows with the work above a block, so only blocks with real work count there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Every block above counts.
    Blocks(u32),
    /// Only blocks above the minimum difficulty count.
    RealBlocks(u32),
}

impl Depth {
    pub const TESTNET4: Self = Self::RealBlocks(2);

    /// The number of counted blocks that must follow.
    #[must_use]
    pub fn required(self) -> u32 {
        match self {
            Self::Blocks(count) | Self::RealBlocks(count) => count,
        }
    }

    /// The first block of a period sets its difficulty, so the 20-minute exception cannot apply to it.
    /// Adapted from Bitcoin Core GetNextWorkRequired, keeping only the test for the exception.
    /// https://github.com/bitcoin/bitcoin/blob/e8e7e91a1144c378dff4da2e2a562eb0f3f2e1d6/src/pow.cpp#L20-L37
    #[must_use]
    pub fn counts(self, height: u32, bits: u32) -> bool {
        match self {
            Self::Blocks(_) => true,
            Self::RealBlocks(_) => {
                bits != MINIMUM_DIFFICULTY_BITS || height % DIFFICULTY_PERIOD == 0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_work_counts_on_testnet4() {
        let real = 0x1a01_7660;
        for (height, bits, counted) in [
            (169_345, real, true),
            (169_345, MINIMUM_DIFFICULTY_BITS, false),
            (DIFFICULTY_PERIOD * 84, MINIMUM_DIFFICULTY_BITS, true),
        ] {
            assert_eq!(Depth::TESTNET4.counts(height, bits), counted, "{height} {bits:x}");
            assert!(Depth::Blocks(6).counts(height, bits));
        }
    }
}
