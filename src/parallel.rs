//! Spread independent work over the CPUs this process may use.

use std::{
    num::NonZero,
    panic::resume_unwind,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

use anyhow::Result;

/// Apply `work` to every item on scoped threads and return the results in item
/// order. After a failure no new item starts, and the first error in item order
/// among those that ran is returned.
///
/// Items start in order, so put the longest ones first.
pub(crate) fn map<T: Sync, R: Send>(
    items: &[T],
    work: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    map_on(usize::MAX, items, work)
}

/// `map` on at most `workers` threads, for work that takes much memory.
pub(crate) fn map_on<T: Sync, R: Send>(
    workers: usize,
    items: &[T],
    work: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let workers = thread::available_parallelism()
        .map_or(1, NonZero::get)
        .min(items.len())
        .min(workers);
    if workers <= 1 {
        return items.iter().map(work).collect();
    }
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    // Keep chunk=1 for small slices so longest-first ordering stays exact;
    // claim small chunks on huge slices to eliminate atomic cache-line bouncing.
    let chunk = if items.len() > workers * 8 {
        (items.len() / (workers * 16)).clamp(1, 32)
    } else {
        1
    };
    #[cfg(test)]
    let settled_ns = crate::image::root::TEST_SETTLED_NS.get();
    let run = || {
        #[cfg(test)]
        crate::image::root::TEST_SETTLED_NS.set(settled_ns);
        let mut done = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let start = next.fetch_add(chunk, Ordering::Relaxed);
            if start >= items.len() {
                break;
            }
            let end = (start + chunk).min(items.len());
            for (offset, item) in items[start..end].iter().enumerate() {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                let result = work(item);
                if result.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                done.push((start + offset, result));
            }
        }
        done
    };
    let mut done = thread::scope(|scope| {
        // This thread works too, so it is fine to get fewer than asked for.
        let threads: Vec<_> = (1..workers)
            .map_while(|_| thread::Builder::new().spawn_scoped(scope, run).ok())
            .collect();
        let mut done = run();
        for thread in threads {
            done.extend(thread.join().unwrap_or_else(|panic| resume_unwind(panic)));
        }
        done
    });
    done.sort_unstable_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_item_order_and_reports_a_failure() -> Result<()> {
        let items: Vec<u32> = (0..1000).collect();
        assert_eq!(
            map(&items, |item| Ok(item * 2))?,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
        let error = map(&items, |item| {
            anyhow::ensure!(*item != 500, "item {item}");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "item 500");
        assert!(map(&[] as &[u32], |_| Ok(()))?.is_empty());
        Ok(())
    }
}
