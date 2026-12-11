//! Stream a single run directly when the input already proves its order and disjointness.

/// Destination and source identity, byte offsets, length and accounting class.
pub(super) type Info = (usize, usize, u64, u64, u64, usize);

pub(super) enum Runs {
    Direct(usize),
    Indexed(Vec<Vec<usize>>),
}

// If already in emission order and disjoint, the input itself is the sole run.
// The destination offset must still increase across source changes.
fn linear(n: usize, info: &impl Fn(usize) -> Info) -> bool {
    let mut prev = None;
    for i in 0..n {
        let (dst, src, at, _, len, _) = info(i);
        let Some(end) = at.checked_add(len) else {
            return false;
        };
        if len == 0 || prev.is_some_and(|(d, s, e)| dst < d || (dst == d && (src < s || at < e))) {
            return false;
        }
        prev = Some((dst, src, end));
    }
    n != 0
}

fn interleaved(n: usize, info: &impl Fn(usize) -> Info) -> bool {
    let mut ends = [(0usize, 0u64); 8];
    let mut used = 0;
    for i in 0..n {
        let (dst, _, at, _, len, _) = info(i);
        let Some(end) = at.checked_add(len) else { return false };
        if len == 0 || end == u64::MAX { return false; }
        if let Some((_, last)) = ends[..used].iter_mut().find(|(to, _)| *to == dst) {
            if at <= *last { return false; }
            *last = end;
        } else {
            if used == ends.len() { return false; }
            ends[used] = (dst, end);
            used += 1;
        }
    }
    true
}

pub(super) fn prepare(
    n: usize,
    info: impl Fn(usize) -> Info,
    fallback: impl FnOnce() -> Vec<Vec<usize>>,
) -> Runs {
    if linear(n, &info) || (n >= 16 && interleaved(n, &info)) {
        Runs::Direct(n)
    } else {
        Runs::Indexed(fallback())
    }
}

impl Runs {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Direct(_) => 1,
            Self::Indexed(r) => r.len(),
        }
    }
    pub(super) fn emit(
        &mut self,
        k: usize,
        info: impl Fn(usize) -> Info,
        batch: bool,
        copy: impl FnMut(usize, u64),
    ) {
        match self {
            Self::Direct(n) => send(0..*n, info, batch, copy),
            Self::Indexed(r) => emit(&mut r[k], info, batch, copy),
        }
    }
}

fn emit(
    run: &mut [usize],
    info: impl Fn(usize) -> Info,
    batch: bool,
    copy: impl FnMut(usize, u64),
) {
    if batch && run.len() > 2 {
        run.sort_unstable_by_key(|&i| {
            let c = info(i);
            (c.0, c.1, c.2)
        });
    }
    send(run.iter().copied(), info, batch, copy);
}

// Fold adjacent source and destination spans only within the same barrier
// interval and accounting class. Never read the next descriptor twice.
fn send(
    indices: impl Iterator<Item = usize>,
    info: impl Fn(usize) -> Info,
    batch: bool,
    mut copy: impl FnMut(usize, u64),
) {
    if !batch {
        for i in indices {
            copy(i, info(i).4)
        }
        return;
    }
    let mut it = indices;
    let Some(mut first) = it.next() else { return };
    let mut current = info(first);
    for i in it {
        let next = info(i);
        let (dst, src, at, off, len, class) = current;
        if (dst, src, class) == (next.0, next.1, next.5)
            && at.checked_add(len) == Some(next.2)
            && off.checked_add(len) == Some(next.3)
            && let Some(total) = len.checked_add(next.4)
        {
            current.4 = total;
        } else {
            copy(first, len);
            first = i;
            current = next;
        }
    }
    copy(first, current.4);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sequence(v: &[Info], fast: bool, batch: bool) -> Vec<Vec<(usize, u64)>> {
        let fallback = || super::super::copy_runs_core(v.len(), |i| (v[i].0, v[i].2, v[i].4));
        let mut p = if fast {
            prepare(v.len(), |i| v[i], fallback)
        } else {
            Runs::Indexed(fallback())
        };
        (0..p.len())
            .map(|k| {
                let mut ops = vec![];
                p.emit(k, |i| v[i], batch, |i, n| ops.push((i, n)));
                ops
            })
            .collect()
    }

    #[test]
    fn direct_only_for_disjoint_writes_in_emission_order() {
        let mut v = vec![
            (1, 1, 0, 0, 4, 0),
            (1, 1, 4, 4, 4, 0),
            (1, 1, 8, 8, 4, 1),
            (2, 1, 0, 0, 4, 0),
        ];
        assert!(linear(v.len(), &|i| v[i]));
        assert_eq!(sequence(&v, true, true), [vec![(0, 8), (2, 4), (3, 4)]]);
        assert_eq!(sequence(&v, true, false), sequence(&v, false, false));
        for bad in [
            (1, 1, 3, 4, 4, 0),
            (1, 0, 4, 4, 4, 0),
            (0, 1, 4, 4, 4, 0),
            (1, 1, 4, 4, 0, 0),
            (1, 1, u64::MAX, 4, 4, 0),
        ] {
            v[1] = bad;
            assert!(!linear(v.len(), &|i| v[i]));
        }
        assert_eq!(prepare(0, |_| unreachable!(), Vec::new).len(), 0);
    }

    fn image(v: &[Info], runs: Vec<Vec<(usize, u64)>>) -> std::collections::BTreeMap<(usize,u64),(usize,u64,usize)> {
        let mut bytes = std::collections::BTreeMap::new();
        for (i, n) in runs.into_iter().flatten() {
            let (dst, src, at, off, _, class) = v[i];
            for k in 0..n {
                bytes.insert((dst, at+k), (src, off+k, class));
            }
        }
        bytes
    }

    #[test]
    fn interleaving_skips_planner_only_for_disjoint_writes() {
        let mut v: Vec<Info> = (0..64).map(|i| (i % 4, i % 7, (i/4*32) as u64, (i*32) as u64, 16, i % 3)).collect();
        assert!(!linear(v.len(), &|i| v[i]));
        assert!(matches!(prepare(v.len(), |i| v[i], || panic!("planner invoked")), Runs::Direct(64)));
        for batch in [false, true] {
            assert_eq!(image(&v, sequence(&v,true,batch)),image(&v,sequence(&v,false,batch)));
        }
        v[4].2 = 16;
        assert!(!interleaved(v.len(), &|i| v[i]));
        v[4].2 = 15;
        assert!(!interleaved(v.len(), &|i| v[i]));
        assert!(matches!(prepare(v.len(), |i| v[i], || vec![vec![0]]), Runs::Indexed(_)));
        let many: Vec<Info> = (0..18).map(|i| (i%9, 1, (i/9*16) as u64, 0, 16, 0)).collect();
        assert!(!interleaved(many.len(), &|i| many[i]));
    }

    #[test]
    #[ignore = "benchmark"]
    fn interleaving_plan_and_emit_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;
        let v: Vec<Info> = (0..4096).map(|i| (i % 4, i % 7, (i/4*32) as u64, (i*32) as u64, 16, i % 3)).collect();
        let run = |fast: bool| {
            let start = Instant::now();
            for _ in 0..200 {
                let items = black_box(&v);
                let fallback = || super::super::copy_runs_core(items.len(), |i| (items[i].0,items[i].2,items[i].4));
                let mut p = if fast { prepare(items.len(), |i| items[i], fallback) } else { Runs::Indexed(fallback()) };
                for j in 0..p.len() {
                    p.emit(j, |i| items[i], true, |i,n| { black_box((i,n)); });
                }
            }
            start.elapsed()
        };
        let mut old = Vec::new(); let mut new = Vec::new();
        for i in 0..7 {
            if i % 2 == 0 { old.push(run(false)); new.push(run(true)); }
            else { new.push(run(true)); old.push(run(false)); }
        }
        old.sort(); new.sort();
        println!("interleaved copy planning median {:?} -> {:?}, {:.2}x",old[3],new[3],old[3].as_secs_f64()/new[3].as_secs_f64());
    }

    #[test]
    fn direct_and_indexed_emission_agree() {
        let mut seed = 391u64;
        for trial in 0..1200 {
            let mut v = vec![];
            for i in 0..trial % 97 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let d = (seed >> 60) as usize % 3;
                let pos = match trial % 4 {
                    0 => i * 8,
                    1 => ((seed >> 30) % 4) * 7,
                    2 => 0,
                    _ => (seed >> 31) % 48,
                };
                let len = if trial % 4 == 3 { 1 + seed % 20 } else { 7 };
                v.push((d, 2, pos, i * 32, len, i as usize % 2));
            }
            for batch in [false, true] {
                if linear(v.len(), &|i| v[i]) {
                    assert_eq!(sequence(&v, true, batch), sequence(&v, false, batch));
                } else {
                    assert_eq!(image(&v, sequence(&v, true, batch)), image(&v, sequence(&v, false, batch)));
                }
            }
        }
    }

    #[test]
    fn direct_emission_preserves_order_and_source_gaps() {
        let mut v = Vec::new();
        for i in 0..512u64 {
            v.push((
                (i / 128) as usize,
                (i / 32) as usize,
                i * 4,
                i * 4 + i / 7,
                4,
                (i / 9) as usize % 2,
            ));
        }
        assert!(linear(v.len(), &|i| v[i]));
        for batch in [false, true] {
            assert_eq!(sequence(&v, true, batch), sequence(&v, false, batch));
        }
        // A source change does not allow overlap in the same destination.
        v[32].2 = v[31].2;
        assert!(!linear(v.len(), &|i| v[i]));
    }
}
