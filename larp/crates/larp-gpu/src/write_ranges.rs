pub(crate) struct OtherWrites<'a> {
    ranges: &'a [(usize, usize, usize)],
    index: Option<Vec<(usize, usize, usize, usize)>>,
    queries: usize,
}

impl<'a> OtherWrites<'a> {
    pub(crate) fn new(ranges: &'a [(usize, usize, usize)]) -> Self {
        Self { ranges, index: None, queries: 0 }
    }

    fn build(ranges: &[(usize, usize, usize)]) -> Vec<(usize, usize, usize, usize)> {
        let mut sorted = ranges.to_vec();
        sorted.sort_unstable_by_key(|r| r.1);
        let mut index = Vec::with_capacity(sorted.len());
        let (mut owner, mut longest, mut second) = (0, 0, 0);
        for (o, start, end) in sorted {
            if o == owner {
                longest = longest.max(end);
            } else if end > longest {
                second = longest;
                owner = o;
                longest = end;
            } else {
                second = second.max(end);
            }
            index.push((start, owner, longest, second));
        }
        index
    }

    fn prefix(&mut self, to: usize) -> Option<(usize, usize, usize)> {
        if self.ranges.len() >= 128 && self.index.is_none() {
            self.queries += 1;
            if self.queries >= 16 {
                self.index = Some(Self::build(self.ranges));
            }
        }
        if let Some(index) = &self.index {
            let n = index.partition_point(|r| r.0 < to);
            return Some(n.checked_sub(1).map_or((0, 0, 0), |i| {
                let (_, owner, longest, second) = index[i];
                (owner, longest, second)
            }));
        }
        None
    }

    pub(crate) fn overlaps(&mut self, excluded: usize, from: usize, to: usize) -> bool {
        if from >= to { return false; }
        if let Some((owner, longest, second)) = self.prefix(to) {
            return (if owner == excluded { second } else { longest }) > from;
        }
        self.ranges.iter().any(|&(owner, a, b)| owner != excluded && a < to && b > from)
    }

    pub(crate) fn unique_owner(&mut self, from: usize, to: usize) -> Option<usize> {
        if from >= to { return None; }
        if let Some((owner, longest, second)) = self.prefix(to) {
            return (longest > from && second <= from).then_some(owner);
        }
        let mut owners = self.ranges.iter().filter(|&&(_, a, b)| a < to && b > from).map(|&(o, _, _)| o);
        let first = owners.next()?;
        owners.all(|o| o == first).then_some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::OtherWrites;

    fn reference(ranges: &[(usize, usize, usize)], owner: usize, a: usize, b: usize) -> bool {
        a < b && ranges.iter().any(|&(o, start, end)| o != owner && start < b && end > a)
    }

    #[test]
    fn indexed_queries_match_linear_scan() {
        let mut seed = 7139u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize
        };
        for count in [0, 1, 127, 128, 129, 1024, 8192] {
            let ranges: Vec<_> = (0..count).map(|_| {
                let start = next() % 16384;
                (next() % 32, start, start + 1 + next() % 512)
            }).collect();
            let mut index = OtherWrites::new(&ranges);
            for _ in 0..8192 {
                let from = next() % 16900;
                let to = from + next() % 1024;
                let owner = next() % 33;
                assert_eq!(index.overlaps(owner, from, to), reference(&ranges, owner, from, to));
                let mut owners = ranges.iter().filter(|&&(_, a, b)| from < to && a < to && b > from).map(|&(o, _, _)| o);
                let expected = owners.next().filter(|&first| owners.all(|o| o == first));
                assert_eq!(index.unique_owner(from,to),expected);
            }
            assert_eq!(index.index.is_some(), count >= 128);
        }
    }

    #[test]
    fn nested_single_owner_and_readback_ranges() {
        let mut ranges = vec![(8, 0, 100), (2, 10, 30), (8, 20, 500), (0, 590, 610)];
        ranges.extend((0..256).map(|i| (8, i, i+1)));
        let mut index = OtherWrites::new(&ranges);
        for _ in 0..32 {
            for (owner, from, to) in [(8,30,590),(8,0,11),(8,600,602),(0,600,602),(2,30,31),(8,30,30),(8,29,30),(8,610,611)] {
                assert_eq!(index.overlaps(owner,from,to),reference(&ranges,owner,from,to));
            }
        }
    }

    #[test]
    fn compare_large_owner_only_workload() {
        use std::hint::black_box;
        use std::time::Instant;
        let ranges: Vec<_> = (0..8192).map(|i| (1+i%2, i*64, i*64+32)).collect();
        let queries: Vec<_> = (0..8192).map(|i| (1+i%2,i*64,i*64+32)).collect();
        let mut linear = Vec::new();
        let mut indexed = Vec::new();
        for _ in 0..5 {
            let start=Instant::now();
            let a=queries.iter().filter(|&&(o,a,b)| reference(black_box(&ranges),o,a,b)).count();
            linear.push(start.elapsed());
            let start=Instant::now();
            let mut ix=OtherWrites::new(black_box(&ranges));
            let b=queries.iter().filter(|&&(o,a,b)| ix.overlaps(o,a,b)).count();
            indexed.push(start.elapsed());
            assert_eq!(black_box(a),black_box(b));
        }
        linear.sort_unstable();
        indexed.sort_unstable();
        println!("write-range query median linear {:.3} ms indexed {:.3} ms",linear[2].as_secs_f64()*1000.0,indexed[2].as_secs_f64()*1000.0);
    }
}
