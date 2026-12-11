use std::sync::{Mutex, OnceLock};

pub(super) struct Published<T> {
    value: OnceLock<T>,
    making: Mutex<()>,
}

impl<T> Published<T> {
    pub(super) const fn new() -> Self {
        Self {
            value: OnceLock::new(),
            making: Mutex::new(()),
        }
    }

    pub(super) fn get(&self) -> Option<&T> {
        if let Some(value) = self.value.get() {
            return Some(value);
        }
        let _making = self.making.lock().unwrap_or_else(|e| e.into_inner());
        self.value.get()
    }

    pub(super) fn get_or_make(&self, make: impl FnOnce() -> Option<T>) -> Option<&T> {
        if let Some(value) = self.value.get() {
            return Some(value);
        }
        let _making = self.making.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = self.value.get() {
            return Some(value);
        }
        let value = make()?;
        assert!(self.value.set(value).is_ok());
        self.value.get()
    }

    pub(super) fn set_initial(&mut self, value: T) {
        assert!(self.value.set(value).is_ok());
    }

    pub(super) fn take(&mut self) -> Option<T> {
        self.value.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn publication_is_once_and_observes_all_initialization() {
        let published = Arc::new(Published::new());
        let gate = Arc::new(Barrier::new(8));
        let calls = Arc::new(AtomicUsize::new(0));
        let uploaded = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (published, gate, calls, uploaded) =
                    (published.clone(), gate.clone(), calls.clone(), uploaded.clone());
                scope.spawn(move || {
                    gate.wait();
                    let value = published.get_or_make(|| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        std::thread::yield_now();
                        uploaded.store(7, Ordering::Relaxed);
                        Some(42)
                    });
                    assert_eq!(value, Some(&42));
                    assert_eq!(uploaded.load(Ordering::Relaxed), 7);
                    assert_eq!(published.get(), Some(&42));
                });
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn absent_and_failed_creation_can_be_retried() {
        let mut value = Published::new();
        assert_eq!(value.get(), None);
        assert_eq!(value.get_or_make(|| None), None);
        assert_eq!(value.get_or_make(|| Some(3)), Some(&3));
        assert_eq!(value.get_or_make(|| panic!("already published")), Some(&3));
        assert_eq!(value.take(), Some(3));
        assert_eq!(value.get(), None);
        value.set_initial(9);
        assert_eq!(value.get(), Some(&9));
    }

    #[test]
    #[ignore = "benchmark"]
    fn published_read_contention() {
        use std::time::Instant;
        const READS: usize = 250_000;
        let value = Published::new();
        let datum = Arc::new(42);
        value.get_or_make(|| Some(datum.clone()));
        let mutex = Mutex::new(Some(datum));
        for workers in [1, 2, 4, 8] {
            let run = |published: bool| {
                let gate = Barrier::new(workers + 1);
                let start = Instant::now();
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        scope.spawn(|| {
                            gate.wait();
                            for _ in 0..READS {
                                if published {
                                    std::hint::black_box(value.get().unwrap().clone());
                                } else {
                                    std::hint::black_box(mutex.lock().unwrap().as_ref().unwrap().clone());
                                }
                            }
                        });
                    }
                    gate.wait();
                });
                start.elapsed().as_secs_f64()
            };
            let mut old = Vec::new();
            let mut new = Vec::new();
            for trial in 0..5 {
                if trial % 2 == 0 {
                    old.push(run(false));
                    new.push(run(true));
                } else {
                    new.push(run(true));
                    old.push(run(false));
                }
            }
            old.sort_by(f64::total_cmp);
            new.sort_by(f64::total_cmp);
            println!("{workers} workers: mutex {:.3} ms, published {:.3} ms, {:.2}x",
                old[2] * 1000.0, new[2] * 1000.0, old[2] / new[2]);
        }
    }

}
