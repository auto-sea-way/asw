//! Work on several threads with the standard library only: asw-core also runs
//! on phones and stays free of rayon.

use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Split `0..n` into one range per CPU, run `work` on each in its own thread,
/// and return the results in order.
pub(crate) fn in_parallel<T: Send>(n: usize, work: impl Fn(Range<usize>) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(1, |t| t.get());
    let size = n.div_ceil(threads).max(1);
    let work = &work;
    std::thread::scope(|scope| {
        let running: Vec<_> = (0..n)
            .step_by(size)
            .map(|start| scope.spawn(move || work(start..(start + size).min(n))))
            .collect();
        running
            .into_iter()
            .map(|t| t.join().expect("worker thread panicked"))
            .collect()
    })
}

/// The same numbers, for several threads to change at once.
pub(crate) fn as_atomic(numbers: &mut [u32]) -> &[AtomicU32] {
    // SAFETY: AtomicU32 has the size and alignment of u32, and the exclusive
    // borrow keeps every other access out while the result is in use.
    unsafe { &*(numbers as *mut [u32] as *const [AtomicU32]) }
}

/// Groups of connected nodes (union-find), joined by several threads at once.
pub(crate) struct Components {
    /// A node of the same group with a lower id, or the node itself when it is
    /// the lowest.
    lower: Vec<AtomicU32>,
}

impl Components {
    pub fn new(num_nodes: usize) -> Self {
        Self {
            lower: (0..num_nodes as u32).map(AtomicU32::new).collect(),
        }
    }

    pub fn join(&self, a: u32, b: u32) {
        let (mut a, mut b) = (self.lowest(a), self.lowest(b));
        while a != b {
            let (low, high) = (a.min(b), a.max(b));
            // Fails when another thread put `high` below another node first.
            let joined = self.lower[high as usize].compare_exchange(high, low, Relaxed, Relaxed);
            if joined.is_ok() {
                return;
            }
            (a, b) = (self.lowest(low), self.lowest(high));
        }
    }

    fn lowest(&self, mut node: u32) -> u32 {
        loop {
            let next = self.lower[node as usize].load(Relaxed);
            if next == node {
                return node;
            }
            // Shorten the way for the next search.
            let after = self.lower[next as usize].load(Relaxed);
            self.lower[node as usize].store(after, Relaxed);
            node = after;
        }
    }

    /// The lowest node id in the group of each node.
    pub fn labels(self) -> Vec<u32> {
        in_parallel(self.lower.len(), |nodes| {
            nodes
                .map(|node| self.lowest(node as u32))
                .collect::<Vec<_>>()
        })
        .concat()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_joined_by_many_threads_match_a_plain_search() {
        // Chains, stars and random pairs over 20,000 nodes, in mixed order.
        let n = 20_000u32;
        let mut state = 1u64;
        let mut random = |below: u32| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 33) as u32 % below
        };
        for pairs in [2_000, 9_000, 15_000] {
            let mut edges: Vec<(u32, u32)> = (0..pairs).map(|_| (random(n), random(n))).collect();
            edges.extend((5_000..7_000).map(|i| (i + 1, i)));
            edges.extend((8_000..9_000).map(|i| (9_000, i)));

            // Lower labels until nothing changes.
            let mut expected: Vec<u32> = (0..n).collect();
            loop {
                let before = expected.clone();
                for &(a, b) in edges.iter().chain(edges.iter().rev()) {
                    let low = expected[a as usize].min(expected[b as usize]);
                    expected[a as usize] = low;
                    expected[b as usize] = low;
                }
                if expected == before {
                    break;
                }
            }
            for _ in 0..20 {
                let components = Components::new(n as usize);
                in_parallel(edges.len(), |part| {
                    for &(a, b) in &edges[part] {
                        components.join(a, b);
                    }
                });
                assert_eq!(components.labels(), expected);
            }
        }
    }
}
