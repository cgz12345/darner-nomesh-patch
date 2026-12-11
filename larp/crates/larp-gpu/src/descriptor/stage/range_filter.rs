use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};

pub(super) struct RangeFilter {
    min: AtomicU64,
    max: AtomicU64,
    bloom: [AtomicU64; 4],
    wide: AtomicBool,
}

impl RangeFilter {
    const BLOCK_SHIFT: u32 = 16;
    const BLOOM_MAX_BLOCKS: u64 = 8;
    const QUERY_MAX_BLOCKS: u64 = 64;

    pub(super) const fn new() -> Self {
        Self {
            min: AtomicU64::new(u64::MAX),
            max: AtomicU64::new(0),
            bloom: [const { AtomicU64::new(0) }; 4],
            wide: AtomicBool::new(false),
        }
    }

    #[inline]
    fn block_bit(block: u64) -> (usize, u64) {
        let h = block.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56;
        ((h >> 6) as usize, 1u64 << (h & 63))
    }

    pub(super) fn record(&self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        if start < self.min.load(SeqCst) {
            self.min.fetch_min(start, SeqCst);
        }
        if end > self.max.load(SeqCst) {
            self.max.fetch_max(end, SeqCst);
        }
        let first = start >> Self::BLOCK_SHIFT;
        let last = (end - 1) >> Self::BLOCK_SHIFT;
        if last - first >= Self::BLOOM_MAX_BLOCKS {
            if !self.wide.load(SeqCst) {
                self.wide.store(true, SeqCst);
            }
            return;
        }
        if self.wide.load(Relaxed) {
            return;
        }
        for b in first..=last {
            let (word, bit) = Self::block_bit(b);
            if self.bloom[word].load(SeqCst) & bit == 0 {
                self.bloom[word].fetch_or(bit, SeqCst);
            }
        }
    }

    pub(super) fn may_meet(&self, start: u64, end: u64) -> bool {
        if end <= start || self.min.load(SeqCst) >= end || self.max.load(SeqCst) <= start {
            return false;
        }
        if self.wide.load(SeqCst) {
            return true;
        }
        let first = start >> Self::BLOCK_SHIFT;
        let last = (end - 1) >> Self::BLOCK_SHIFT;
        if last - first >= Self::QUERY_MAX_BLOCKS {
            return true;
        }
        for b in first..=last {
            let (word, bit) = Self::block_bit(b);
            if self.bloom[word].load(SeqCst) & bit != 0 {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_misses_edges_or_wide_ranges() {
        let f = RangeFilter::new();
        assert!(!f.may_meet(1, 2));
        for (start, end) in [(0, 1), (65535, 65537), (1 << 42, (1 << 42) + 16),
                             (u64::MAX - 900_000, u64::MAX)] {
            f.record(start, end);
            for (a, b) in [(start, start + 1), (end - 1, end), (start, end)] {
                assert!(f.may_meet(a, b));
            }
        }
        assert!(!f.may_meet(4, 4));
    }

    #[test]
    fn randomized_filter_never_rejects_exact_overlap() {
        let mut seed = 93841u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for wide in [false, true] {
            let f = RangeFilter::new();
            let mut ranges = Vec::new();
            for _ in 0..48 {
                let a = random() % (1 << 34);
                let b = a + 1 + random() % if wide { 1 << 22 } else { 1 << 15 };
                f.record(a, b);
                ranges.push((a, b));
            }
            for _ in 0..30_000 {
                let a = random() % (1 << 34);
                let b = a + 1 + random() % (1 << 22);
                assert!(!ranges.iter().any(|&(s,e)| s < b && a < e) || f.may_meet(a,b));
            }
        }
    }

    #[test]
    fn concurrent_recording_is_visible_after_sequence_publication() {
        use std::sync::atomic::AtomicUsize;
        let f = RangeFilter::new();
        let seq = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 1..2048 {
                    let a = i as u64 * 65536;
                    f.record(a, a + 8);
                    seq.store(i, SeqCst);
                }
            });
            scope.spawn(|| {
                for _ in 0..10240 {
                    let i = seq.load(SeqCst);
                    if i != 0 {
                        let a = i as u64 * 65536;
                        assert!(f.may_meet(a, a + 8));
                    }
                }
            });
        });
    }

    #[test]
    #[ignore = "benchmark"]
    fn sparse_ranges_skip_scan() {
        use std::hint::black_box;
        use std::time::Instant;
        let f = RangeFilter::new();
        let ranges: Vec<_> = (0..64u64).map(|i| (i * 65536 * 8, i * 65536 * 8 + 1024)).collect();
        for &(a,b) in &ranges { f.record(a,b); }
        let queries: Vec<_> = (0..65536u64).map(|i| {
            let a = (i.wrapping_mul(7919) % 512) * 65536;
            (a, a+16)
        }).collect();
        let run = |filtered: bool| {
            let now = Instant::now();
            let mut hits = 0;
            for &(a,b) in black_box(&queries) {
                if !filtered || f.may_meet(a,b) {
                    hits += ranges.iter().filter(|&&(s,e)| s < b && a < e).count();
                }
            }
            (now.elapsed(), hits)
        };
        let mut old = Vec::new(); let mut new = Vec::new();
        for _ in 0..7 {
            let (a, x) = run(false); let (b,y) = run(true);
            assert_eq!(x,y); old.push(a); new.push(b);
        }
        old.sort(); new.sort();
        println!("range filter median {:?} -> {:?}, {:.2}x", old[3], new[3], old[3].as_secs_f64()/new[3].as_secs_f64());
    }
}
