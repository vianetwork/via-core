//! Pure rules for a Bitcoin chain that can replace its newest blocks.

mod ancestry;
mod depth;

pub use ancestry::{common_ancestor, ForkError, ROLLBACK_SEARCH_LIMIT};
pub use depth::Depth;
