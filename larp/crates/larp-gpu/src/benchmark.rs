use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

struct Capture {
    file: BufWriter<std::fs::File>,
    phase_path: std::path::PathBuf,
    start: Instant,
    sampled: Option<Instant>,
    failed: bool,
    phases: Option<BufWriter<std::fs::File>>,
    phases_failed: bool,
}

static CAPTURE: OnceLock<Option<Mutex<Capture>>> = OnceLock::new();
static FAST: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn fast_draw() {
    FAST.fetch_add(1, Relaxed);
}

pub(crate) fn dropped_draw() {
    DROPPED.fetch_add(1, Relaxed);
}

fn capture() -> Option<&'static Mutex<Capture>> {
    CAPTURE.get_or_init(|| {
        let path = std::env::var_os("LARP_BENCH_CSV")?;
        let mut file = BufWriter::new(match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(?path, %error, "benchmark capture not opened");
                return None;
            }
        });
        if writeln!(file, "elapsed_us,window,frame_us,local_used_bytes,local_budget_bytes,shared_used_bytes,fast_draws_total,dropped_draws_total").and_then(|_| file.flush()).is_err() {
            tracing::warn!(?path, "benchmark CSV header could not be written");
            return None;
        }
        Some(Mutex::new(Capture { file, phase_path: std::path::PathBuf::from(path).with_extension("phases.csv"), start: Instant::now(), sampled: None, failed: false, phases: None, phases_failed: false }))
    }).as_ref()
}

pub(crate) fn record(window: usize, now: Instant, interval: Duration) {
    let Some(capture) = capture() else { return };
    let mut c = capture.lock().unwrap_or_else(|e| e.into_inner());
    if c.failed { return; }
    let sample = c.sampled.is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1));
    let elapsed = now.saturating_duration_since(c.start).as_micros();
    let interval = interval.as_micros();
    let memory = if sample {
        c.sampled = Some(now);
        crate::host::host_if_initialized().and_then(|h| h.video_memory_groups())
    } else { None };
    let fast = FAST.load(Relaxed);
    let dropped = DROPPED.load(Relaxed);
    let written = match memory {
        Some([local, shared]) => writeln!(c.file, "{elapsed},{window},{interval},{},{},{},{fast},{dropped}", local[1], local[0], shared[1]),
        None => writeln!(c.file, "{elapsed},{window},{interval},,,,{fast},{dropped}"),
    };
    if written.and_then(|_| if sample { c.file.flush() } else { Ok(()) }).is_err() {
        c.failed = true;
        tracing::warn!("benchmark capture failed; results are incomplete");
    }
}

pub(crate) fn phases(frames: f64, data: &[(f64, f64, f64, String)]) {
    let Some(capture) = capture() else { return };
    let mut c = capture.lock().unwrap_or_else(|e| e.into_inner());
    if c.failed || c.phases_failed || data.is_empty() { return; }
    let elapsed = c.start.elapsed().as_micros();
    let result = (|| -> std::io::Result<()> {
        if c.phases.is_none() {
            let mut file = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(&c.phase_path)?);
            writeln!(file, "elapsed_us,frames,phase,ms_per_frame,stretches_per_frame,longest_ms")?;
            c.phases = Some(file);
        }
        let file = c.phases.as_mut().unwrap();
        for (ms, count, longest, name) in data {
            let name = name.replace('"', "\"\"");
            writeln!(file, "{elapsed},{frames:.0},\"{name}\",{ms:.6},{count:.6},{longest:.6}")?;
        }
        file.flush()
    })();
    if let Err(error) = result {
        c.phases_failed = true;
        tracing::warn!(%error, "benchmark GPU phase capture failed");
    }
}
