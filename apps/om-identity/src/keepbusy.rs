//! Keeps the machine's CPU use from looking idle.
//!
//! Oracle Cloud stops "idle" Always Free VMs: ones whose CPU use stays under
//! 20% (95th percentile over 7 days). This server barely uses any CPU, so with
//! `--min-cpu` it tops the whole machine's use up to that level with busy
//! work. The work runs at the lowest possible priority (`SCHED_IDLE`), so it
//! only gets CPU time nothing else wants: the server and the rest of the
//! system always come first. When real use is above the target it does nothing.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the machine's CPU use is measured and the busy work adjusted.
const MEASURE_EVERY: Duration = Duration::from_secs(2);
/// Busy work runs in slices: busy for part of each, asleep for the rest.
const SLICE: Duration = Duration::from_millis(50);

/// Cumulative CPU time counters from the first line of /proc/stat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CpuTimes {
    busy: u64,
    total: u64,
}

/// Parse the aggregate `cpu` line of /proc/stat. Busy is user, nice, system,
/// irq and softirq; total adds idle, iowait and steal (time the hypervisor
/// gave to other VMs), as monitoring agents count it.
pub fn parse_proc_stat(s: &str) -> Option<CpuTimes> {
    let line = s.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line.split_whitespace().skip(1).map_while(|f| f.parse().ok()).collect();
    let at = |i: usize| v.get(i).copied().unwrap_or(0);
    let (user, nice, system, idle, iowait, irq, softirq, steal) = (at(0), at(1), at(2), at(3), at(4), at(5), at(6), at(7));
    let busy = user + nice + system + irq + softirq;
    (v.len() >= 4).then_some(CpuTimes { busy, total: busy + idle + iowait + steal })
}

/// Share of the machine's CPU that was busy between two readings (0..=1).
pub fn busy_between(a: CpuTimes, b: CpuTimes) -> Option<f64> {
    let total = b.total.checked_sub(a.total)?;
    (total > 0).then(|| (b.busy.saturating_sub(a.busy) as f64 / total as f64).clamp(0.0, 1.0))
}

/// One controller step: nudge each worker's duty cycle (0..=1, the share of
/// one core it keeps busy) so the machine's use moves towards `target`.
/// Real load above the target winds the busy work down to nothing.
pub fn next_duty(duty: f64, measured: f64, target: f64, cpus: usize, workers: usize) -> f64 {
    // Each worker at full duty adds 1/cpus of the machine.
    let per_worker = 1.0 / cpus.max(1) as f64;
    let step = 0.6 * (target - measured) / (per_worker * workers.max(1) as f64);
    (duty + step).clamp(0.0, 1.0)
}

/// Start keeping the machine at least `target_percent` busy.
pub fn start(target_percent: u32) {
    let target = (target_percent.min(90) as f64) / 100.0;
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let workers = ((target * cpus as f64).ceil() as usize).clamp(1, cpus);
    let duty = Arc::new(AtomicU32::new(0)); // parts per million of a slice
    for i in 0..workers {
        let duty = duty.clone();
        let _ = std::thread::Builder::new().name(format!("keep-busy-{i}")).spawn(move || worker(&duty));
    }
    let _ = std::thread::Builder::new().name("keep-busy".into()).spawn(move || controller(&duty, target, cpus, workers));
    tracing::info!("keeping CPU use at {target_percent}% or more (lowest-priority busy work on {workers} of {cpus} CPUs)");
}

fn controller(duty_out: &AtomicU32, target: f64, cpus: usize, workers: usize) {
    let read = || std::fs::read_to_string("/proc/stat").ok().as_deref().and_then(parse_proc_stat);
    let Some(mut last) = read() else {
        return tracing::warn!("can't read /proc/stat; not keeping the CPU busy");
    };
    let mut duty = 0.0;
    let (mut sum, mut n, mut low, mut since) = (0.0, 0u32, 0u32, Instant::now());
    loop {
        std::thread::sleep(MEASURE_EVERY);
        let Some(now) = read() else { continue };
        let Some(measured) = busy_between(last, now) else { continue };
        last = now;
        duty = next_duty(duty, measured, target, cpus, workers);
        duty_out.store((duty * 1e6) as u32, Ordering::Relaxed);
        sum += measured;
        n += 1;
        low += u32::from(measured < target * 0.8);
        if since.elapsed() >= Duration::from_secs(600) {
            let below = 100.0 * low as f64 / n as f64;
            tracing::info!("CPU use averaged {:.0}% over 10 min (busy work at {:.0}%)", 100.0 * sum / n as f64, duty * 100.0);
            if below > 5.0 && duty >= 0.99 {
                tracing::warn!(
                    "CPU use was well under {:.0}% for {below:.0}% of the last 10 min even at full busy work; the host may be limiting this VM",
                    target * 100.0
                );
            }
            (sum, n, low, since) = (0.0, 0, 0, Instant::now());
        }
    }
}

fn worker(duty: &AtomicU32) {
    lowest_priority();
    loop {
        let d = duty.load(Ordering::Relaxed) as f64 / 1e6;
        if d <= 0.0 {
            std::thread::sleep(SLICE);
            continue;
        }
        let start = Instant::now();
        let busy = SLICE.mul_f64(d);
        let mut x = 0u64;
        while start.elapsed() < busy {
            for i in 0..1000u64 {
                x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(i));
            }
        }
        if let Some(rest) = SLICE.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Run this thread only when nothing else wants the CPU.
fn lowest_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // musl's sched_setscheduler() is a stub, so make the system call
        // directly. pid 0 means this thread; the kernel's sched_param is a
        // single int (the priority, 0 for SCHED_IDLE).
        let priority: libc::c_int = 0;
        if libc::syscall(libc::SYS_sched_setscheduler, 0, libc::SCHED_IDLE, &priority as *const libc::c_int) != 0 {
            tracing::warn!("couldn't lower busy-work priority to SCHED_IDLE: {}", std::io::Error::last_os_error());
        }
        // And the lowest nice level, in case the scheduler class is ignored.
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat() {
        let s = "cpu  159604 84787 73985 9250212 234739 0 3007 441281 0 0\ncpu0 1 2 3 4\n";
        let t = parse_proc_stat(s).unwrap();
        assert_eq!(t.busy, 159604 + 84787 + 73985 + 3007);
        assert_eq!(t.total, t.busy + 9250212 + 234739 + 441281);
        assert!(parse_proc_stat("intr 1 2 3").is_none());
    }

    #[test]
    fn busy_share_between_readings() {
        let a = CpuTimes { busy: 100, total: 1000 };
        let b = CpuTimes { busy: 150, total: 1200 };
        assert_eq!(busy_between(a, b), Some(0.25));
        assert_eq!(busy_between(a, a), None);
    }

    #[test]
    fn controller_settles_on_target_and_backs_off_under_real_load() {
        // A 2-CPU machine with 3% real use and one worker: the worker should
        // settle near (25% - 3%) * 2 = 44% of a core.
        let (cpus, workers, target, real) = (2, 1, 0.25, 0.03);
        let mut duty = 0.0;
        for _ in 0..50 {
            let measured = real + duty / cpus as f64;
            duty = next_duty(duty, measured, target, cpus, workers);
        }
        assert!((duty - 0.44).abs() < 0.01, "{duty}");
        // Real load above the target: busy work stops.
        for _ in 0..10 {
            let measured = 0.40 + duty / cpus as f64;
            duty = next_duty(duty, measured, target, cpus, workers);
        }
        assert_eq!(duty, 0.0);
    }
}
