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
    cpu_path: std::path::PathBuf,
    cpu: Option<BufWriter<std::fs::File>>,
    cpu_failed: bool,
}

static CAPTURE: OnceLock<Option<Mutex<Capture>>> = OnceLock::new();
static NATIVE_PRESENT: AtomicU64 = AtomicU64::new(0);
static GENERATED_PRESENT: AtomicU64 = AtomicU64::new(0);
static FAILED_PRESENT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn present_result(generated: bool, result: i32) {
    let counter = if result != 0 { &FAILED_PRESENT } else if generated { &GENERATED_PRESENT } else { &NATIVE_PRESENT };
    counter.fetch_add(1, Relaxed);
}

#[cfg(test)]
#[test]
fn successful_present_counts_exclude_nonzero_status() {
    let before = [NATIVE_PRESENT.load(Relaxed), GENERATED_PRESENT.load(Relaxed), FAILED_PRESENT.load(Relaxed)];
    present_result(false, 0);
    present_result(true, 0);
    present_result(true, -1);
    present_result(false, 1);
    assert_eq!([NATIVE_PRESENT.load(Relaxed), GENERATED_PRESENT.load(Relaxed), FAILED_PRESENT.load(Relaxed)], [before[0]+1,before[1]+1,before[2]+2]);
}

static FAST: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static MESH_SCOPED: AtomicU64 = AtomicU64::new(0);
static MESH_PRUNED: AtomicU64 = AtomicU64::new(0);
static MESH_INDEXED: AtomicU64 = AtomicU64::new(0);
static MESH_FUSED: AtomicU64 = AtomicU64::new(0);
const CPU_NAMES: [&str; 7] = ["submission", "plan_card_order", "late_blocked", "copyback_record", "mesh_batch_record", "heap_upload_send", "descriptor_sweep"];
static CPU_NS: [AtomicU64; CPU_NAMES.len()] = [const { AtomicU64::new(0) }; CPU_NAMES.len()];
static CPU_CALLS: [AtomicU64; CPU_NAMES.len()] = [const { AtomicU64::new(0) }; CPU_NAMES.len()];

fn cpu_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("LARP_BENCH_CPU").is_some_and(|v| v == "1") && std::env::var_os("LARP_BENCH_CSV").is_some())
}

#[derive(Clone, Copy)]
pub(crate) enum CpuPhase { Submission, Plan, Blocked, Copyback, Mesh, Upload, DescriptorSweep }

pub(crate) struct CpuZone {
    phase: usize,
    started: Option<Instant>,
}

pub(crate) fn cpu_zone(phase: CpuPhase) -> CpuZone {
    CpuZone { phase: phase as usize, started: cpu_enabled().then(Instant::now) }
}

impl Drop for CpuZone {
    fn drop(&mut self) {
        if let Some(start) = self.started {
            CPU_NS[self.phase].fetch_add(start.elapsed().as_nanos().min(u64::MAX as u128) as u64, Relaxed);
            CPU_CALLS[self.phase].fetch_add(1, Relaxed);
        }
    }
}

fn cpu_sample(c: &mut Capture, elapsed: u128) {
    if !cpu_enabled() || c.cpu_failed { return; }
    let result = (|| -> std::io::Result<()> {
        if c.cpu.is_none() {
            let mut file = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(&c.cpu_path)?);
            writeln!(file, "elapsed_us,phase,total_ns,total_calls")?;
            c.cpu = Some(file);
        }
        let file = c.cpu.as_mut().unwrap();
        for (i, name) in CPU_NAMES.iter().enumerate() {
            writeln!(file, "{elapsed},{name},{},{}", CPU_NS[i].load(Relaxed), CPU_CALLS[i].load(Relaxed))?;
        }
        file.flush()
    })();
    if let Err(error) = result {
        c.cpu_failed = true;
        tracing::warn!(%error, "benchmark CPU phase capture failed");
    }
}


pub(crate) fn fast_draw() {
    FAST.fetch_add(1, Relaxed);
}

pub(crate) fn dropped_draw() {
    DROPPED.fetch_add(1, Relaxed);
}

pub(crate) fn mesh_scoped_barrier() {
    MESH_SCOPED.fetch_add(1, Relaxed);
}

pub(crate) fn mesh_pruned_draw() { MESH_PRUNED.fetch_add(1, Relaxed); }
pub(crate) fn mesh_indexed_draw() { MESH_INDEXED.fetch_add(1, Relaxed); }
pub(crate) fn mesh_fused_draw() { MESH_FUSED.fetch_add(1, Relaxed); }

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
        if writeln!(file, "elapsed_us,window,frame_us,local_used_bytes,local_budget_bytes,shared_used_bytes,fast_draws_total,dropped_draws_total,mesh_scoped_barriers_total,mesh_pruned_draws_total,mesh_indexed_draws_total,mesh_fused_draws_total,native_present_ok_total,generated_present_ok_total,present_nonzero_total").and_then(|_| file.flush()).is_err() {
            tracing::warn!(?path, "benchmark CSV header could not be written");
            return None;
        }
        Some(Mutex::new(Capture { file, phase_path: std::path::PathBuf::from(&path).with_extension("phases.csv"), start: Instant::now(), sampled: None, failed: false, phases: None, phases_failed: false, cpu_path: std::path::PathBuf::from(path).with_extension("cpu.csv"), cpu: None, cpu_failed: false }))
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
    if sample { cpu_sample(&mut c, elapsed); }
    let fast = FAST.load(Relaxed);
    let dropped = DROPPED.load(Relaxed);
    let scoped = MESH_SCOPED.load(Relaxed);
    let pruned = MESH_PRUNED.load(Relaxed);
    let indexed = MESH_INDEXED.load(Relaxed);
    let fused = MESH_FUSED.load(Relaxed);
    let native = NATIVE_PRESENT.load(Relaxed);
    let generated = GENERATED_PRESENT.load(Relaxed);
    let nonzero = FAILED_PRESENT.load(Relaxed);
    let written = match memory {
        Some([local, shared]) => writeln!(c.file, "{elapsed},{window},{interval},{},{},{},{fast},{dropped},{scoped},{pruned},{indexed},{fused},{native},{generated},{nonzero}", local[1], local[0], shared[1]),
        None => writeln!(c.file, "{elapsed},{window},{interval},,,,{fast},{dropped},{scoped},{pruned},{indexed},{fused},{native},{generated},{nonzero}"),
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
