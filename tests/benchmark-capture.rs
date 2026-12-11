extern crate self as tracing;

#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => {};
}

mod host {
    pub struct Host;
    static HOST: Host = Host;

    impl Host {
        pub fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
            Some([[2000, 1000, 0, 0], [4000, 500, 0, 0]])
        }
    }

    pub fn host_if_initialized() -> Option<&'static Host> { Some(&HOST) }
}

#[path = "../larp/crates/larp-gpu/src/benchmark.rs"]
mod benchmark;

fn main() {
    use std::time::{Duration, Instant};
    let mode = std::env::args().nth(1).expect("mode");
    if mode == "disabled" {
        benchmark::record(42, Instant::now(), Duration::from_millis(20));
        return;
    }
    let path = std::path::PathBuf::from(std::env::var_os("LARP_BENCH_CSV").unwrap());
    assert!(!path.exists());
    let start = Instant::now();
    benchmark::record(42, start, Duration::from_millis(20));
    { let _cpu = benchmark::cpu_zone(benchmark::CpuPhase::Plan); std::thread::sleep(Duration::from_millis(1)); }
    benchmark::fast_draw();
    benchmark::dropped_draw();
    benchmark::mesh_scoped_barrier();
    benchmark::mesh_pruned_draw();
    benchmark::mesh_indexed_draw();
    benchmark::mesh_fused_draw();
    benchmark::present_result(false, 0);
    benchmark::present_result(true, 0);
    benchmark::present_result(true, -1);
    benchmark::present_result(false, 1);
    benchmark::record(42, start + Duration::from_millis(20), Duration::from_millis(20));
    benchmark::record(42, start + Duration::from_millis(1100), Duration::from_millis(1080));
    benchmark::phases(10.0, &[(1.25, 2.0, 0.75, "quoted \"phase\"".to_owned())]);
    let frame = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<_> = frame.lines().collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].ends_with(",native_present_ok_total,generated_present_ok_total,present_nonzero_total"));
    assert!(lines[1].ends_with(",42,20000,1000,2000,500,0,0,0,0,0,0,0,0,0"));
    assert!(lines[2].ends_with(",42,20000,,,,1,1,1,1,1,1,1,1,2"));
    assert!(lines[3].ends_with(",42,1080000,1000,2000,500,1,1,1,1,1,1,1,1,2"));
    let phases = std::fs::read_to_string(path.with_extension("phases.csv")).unwrap();
    assert!(phases.contains(",10,\"quoted \"\"phase\"\"\",1.250000,2.000000,0.750000"));
    if std::env::var_os("LARP_BENCH_CPU").is_some_and(|v| v == "1") {
        let cpu = std::fs::read_to_string(path.with_extension("cpu.csv")).unwrap();
        assert!(cpu.lines().any(|l| l.contains(",plan_card_order,") && l.ends_with(",1")));
    } else { assert!(!path.with_extension("cpu.csv").exists()); }
    println!("benchmark capture: PASS");
}
