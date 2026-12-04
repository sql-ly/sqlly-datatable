//! Data-parallel helpers for whole-data-set scans (filtering, search).
//!
//! Formatting dominates those scans and is independent per row, so large
//! scans split their row range across the machine's cores with scoped
//! threads (borrowing the rows directly, nothing copied). Small scans, and
//! wasm builds (no threads), run inline.

use std::ops::Range;

/// Below this many units of work a scan runs on the calling thread: thread
/// start-up would cost more than it saves.
const PARALLEL_THRESHOLD: usize = 32_768;

/// Split `0..len` into contiguous ranges, run `f` on each (in parallel when
/// `work` — an estimate of the total cost, e.g. rows × columns — is large),
/// and return the per-range results in range order.
pub(crate) fn map_ranges<T, F>(len: usize, work: usize, f: F) -> Vec<T>
where
    T: Send,
    F: Fn(Range<usize>) -> T + Sync,
{
    let threads = thread_count(work).min(len.max(1));
    if threads <= 1 {
        return vec![f(0..len)];
    }
    let chunk = len.div_ceil(threads);
    let ranges: Vec<Range<usize>> = (0..threads)
        .map(|i| (i * chunk).min(len)..((i + 1) * chunk).min(len))
        .filter(|r| !r.is_empty())
        .collect();
    std::thread::scope(|scope| {
        let f = &f;
        let handles: Vec<_> = ranges
            .into_iter()
            .map(|range| scope.spawn(move || f(range)))
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(value) => value,
                // Re-raise a worker's panic on the calling thread.
                Err(payload) => std::panic::resume_unwind(payload),
            })
            .collect()
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn thread_count(work: usize) -> usize {
    if work < PARALLEL_THRESHOLD {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(16)
}

#[cfg(target_arch = "wasm32")]
fn thread_count(_work: usize) -> usize {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_back_in_range_order_and_cover_everything() {
        for (len, work) in [(0, 0), (1, 1), (10, 10), (100_000, 1_000_000)] {
            let parts = map_ranges(len, work, |r| r.collect::<Vec<_>>());
            let joined: Vec<usize> = parts.into_iter().flatten().collect();
            assert_eq!(joined, (0..len).collect::<Vec<_>>(), "len {len}");
        }
    }
}
