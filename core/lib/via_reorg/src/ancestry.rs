use std::future::Future;

/// Count displaced stored blocks, independently of forward catch-up and confirmation depth.
pub const ROLLBACK_SEARCH_LIMIT: u32 = 100;

#[derive(Debug, PartialEq)]
pub enum ForkError<E> {
    MissingHistory,
    BeyondLimit,
    Source(E),
}

/// Adapted from LDK's find_difference_from_header, keeping its traversal order.
/// A checked descending slice supplies stored parents and Via bounds the old side only.
/// The scanner fetches replacement bodies later, so the walk retains no connected blocks.
/// https://github.com/lightningdevkit/rust-lightning/blob/d7a980641c6325ddda5072a0f470ef8392676cf5/lightning-block-sync/src/lib.rs#L417-L445
pub async fn common_ancestor<H: Copy + Eq, E, F: Future<Output = Result<H, E>>>(
    mut current: (u32, H),
    stored: &[(u32, H, H)],
    mut active_parent: impl FnMut(u32, H) -> F,
) -> Result<(u32, H), ForkError<E>> {
    let mut headers = stored.iter();
    let mut previous = headers.next().ok_or(ForkError::MissingHistory)?;
    let old_tip = previous.0;
    loop {
        if current == (previous.0, previous.1) {
            return Ok(current);
        }
        let current_height = current.0;
        let previous_height = previous.0;
        if current_height <= previous_height {
            if old_tip - previous_height == ROLLBACK_SEARCH_LIMIT {
                return Err(ForkError::BeyondLimit);
            }
            let parent = headers.next().ok_or(ForkError::MissingHistory)?;
            if parent.0.checked_add(1) != Some(previous_height) || parent.1 != previous.2 {
                return Err(ForkError::MissingHistory);
            }
            previous = parent;
        }
        if current_height >= previous_height {
            let height = current_height.checked_sub(1).ok_or(ForkError::MissingHistory)?;
            let hash = active_parent(current_height, current.1).await.map_err(ForkError::Source)?;
            current = (height, hash);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::ready,
        pin::pin,
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
    };

    use super::*;

    // Both lookups are in memory, so a walk must finish in its first poll.
    fn walk(
        tip: u32,
        stored: &[(u32, u32, u32)],
        parent: impl Fn(u32, u32) -> Result<u32, ()>,
    ) -> Result<(u32, u32), ForkError<()>> {
        struct Immediate;
        impl Wake for Immediate {
            fn wake(self: Arc<Self>) {
                unreachable!()
            }
        }
        let waker = Waker::from(Arc::new(Immediate));
        let mut result =
            pin!(common_ancestor((tip, tip), stored, |h, hash| ready(parent(h, hash))));
        let Poll::Ready(value) = result.as_mut().poll(&mut Context::from_waker(&waker)) else {
            panic!("unexpected pending parent")
        };
        value
    }

    #[test]
    fn counts_only_removed_blocks_and_accepts_the_exact_limit() {
        let path = |tip| (1..=tip).rev().map(|h| (h, h + 1000, h + 999)).collect::<Vec<_>>();
        let parent = |h, hash| {
            assert_eq!(h, hash);
            Ok(if h == 2 { 1001 } else { h - 1 })
        };
        assert_eq!(walk(320, &path(101), parent), Ok((1, 1001)));
        assert_eq!(walk(102, &path(102), parent), Err(ForkError::BeyondLimit));
        assert_eq!(walk(2, &path(3), parent), Ok((1, 1001)));
        assert_eq!(walk(3, &[(3, 3, 2)], |_, _| unreachable!()), Ok((3, 3)));
    }

    #[test]
    fn distinguishes_missing_links_from_unavailable_source() {
        for path in
            [vec![], vec![(3, 13, 12)], vec![(3, 13, 12), (1, 12, 0)], vec![(3, 13, 12), (2, 1, 0)]]
        {
            assert_eq!(walk(3, &path, |_, _| unreachable!()), Err(ForkError::MissingHistory));
        }
        assert_eq!(walk(3, &[(3, 13, 12), (2, 12, 0)], |_, _| Err(())), Err(ForkError::Source(())));
    }
}
