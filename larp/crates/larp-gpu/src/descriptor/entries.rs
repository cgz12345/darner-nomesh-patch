use super::{GENERATIONS, View};
use std::collections::BTreeSet;

const PAGE: usize = 1024;
const WORDS: usize = PAGE / 64;

struct Page {
    slots: Option<Box<[Option<View>]>>,
    generation: Box<[u32]>,
    free: [u64; WORDS],
    available: usize,
}

impl Page {
    fn new() -> Self {
        Self { slots: None, generation: vec![1; PAGE].into_boxed_slice(), free: [u64::MAX; WORDS], available: PAGE }
    }

    fn insert(&mut self, view: View) -> usize {
        let (word, mask) = self.free.iter_mut().enumerate().find(|(_, mask)| **mask != 0).expect("page has a free entry");
        let bit = mask.trailing_zeros() as usize;
        *mask &= !(1 << bit);
        let offset = word * 64 + bit;
        let slots = self.slots.get_or_insert_with(|| (0..PAGE).map(|_| None).collect());
        slots[offset] = Some(view);
        self.available -= 1;
        offset
    }

    fn release(&mut self, offset: usize, generation: u32) -> bool {
        if self.generation[offset] != generation {
            return false;
        }
        if self.slots.as_mut().and_then(|s| s[offset].take()).is_none() {
            return false;
        }
        self.generation[offset] = ((generation + 1) & GENERATIONS).max(1);
        self.free[offset / 64] |= 1 << (offset % 64);
        self.available += 1;
        true
    }
}

pub(super) struct Entries {
    pages: Vec<Page>,
    available: BTreeSet<(usize, usize)>,
    high: usize,
    live: usize,
}

impl Entries {
    pub(super) const fn new() -> Self {
        Self { pages: Vec::new(), available: BTreeSet::new(), high: 0, live: 0 }
    }

    pub(super) fn get(&self, i: u32) -> Option<(&View, u32)> {
        let i = i as usize;
        let page = self.pages.get(i / PAGE)?;
        let offset = i % PAGE;
        Some((page.slots.as_ref()?.get(offset)?.as_ref()?, page.generation[offset]))
    }

    pub(super) fn insert(&mut self, view: View) -> u32 {
        let (free, p) = self.available.pop_first().unwrap_or_else(|| {
            let p = self.pages.len();
            self.pages.push(Page::new());
            (PAGE, p)
        });
        let page = &mut self.pages[p];
        let offset = page.insert(view);
        if free > 1 {
            self.available.insert((free - 1, p));
        }
        let i = p * PAGE + offset;
        self.high = self.high.max(i + 1);
        self.live += 1;
        u32::try_from(i).expect("descriptor entry index exceeds u32")
    }

    pub(super) fn release(&mut self, i: u32, generation: u32) -> bool {
        let i = i as usize;
        let p = i / PAGE;
        let Some(page) = self.pages.get_mut(p) else { return false };
        let old = page.available;
        if !page.release(i % PAGE, generation) {
            return false;
        }
        if old != 0 {
            self.available.remove(&(old, p));
        }
        self.available.insert((old + 1, p));
        self.live -= 1;
        true
    }

    pub(super) fn trim_empty(&mut self) -> usize {
        let mut released = 0;
        for page in &mut self.pages {
            if page.available == PAGE && page.slots.take().is_some() {
                released += 1;
            }
        }
        released
    }

    #[cfg(feature = "diagnostics")]
    pub(super) fn len(&self) -> usize { self.high }
    #[cfg(feature = "diagnostics")]
    pub(super) fn free_len(&self) -> usize { self.high - self.live }
    #[cfg(feature = "diagnostics")]
    pub(super) fn bytes(&self) -> u64 {
        let held = self.pages.iter().filter(|p| p.slots.is_some()).count();
        (held * PAGE * size_of::<Option<View>>() + self.pages.len() * PAGE * size_of::<u32>() + self.pages.capacity() * size_of::<Page>()) as u64
    }
    #[cfg(feature = "diagnostics")]
    pub(super) fn views(&self) -> impl Iterator<Item = &View> {
        self.pages.iter().filter_map(|p| p.slots.as_ref()).flat_map(|s| s.iter().filter_map(Option::as_ref))
    }
}

#[test]
fn empty_page_reclaim_keeps_generations_and_live_entries() {
    let mut entries = Entries::new();
    let view = || View::Unordered(1, 2, None);
    let ids: Vec<_> = (0..PAGE+1).map(|_| entries.insert(view())).collect();
    for &id in &ids[..PAGE] {
        assert!(entries.release(id, 1));
        assert!(entries.get(id).is_none());
    }
    assert_eq!(entries.trim_empty(), 1);
    assert_eq!(entries.get(ids[PAGE]).unwrap().1, 1);
    assert!(!entries.release(0, 1));
    assert_eq!(entries.insert(view()), ids[PAGE] + 1);
    for _ in 0..PAGE-2 { entries.insert(view()); }
    let id = entries.insert(view());
    assert_eq!(id, 0);
    assert_eq!(entries.get(id).unwrap().1, 2);
    assert!(!entries.release(id, 1));
}
