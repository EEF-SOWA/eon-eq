//! CPU and memory of the whole Mac, plus CamillaTap's own and its camilladsp's DSP load, for the menu bar.

use std::ffi::{c_char, c_void};
use std::time::{Duration, Instant};

/// Slow enough that reading the numbers doesn't show up in them.
const EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct Usage {
    /// Percent of one core, as Activity Monitor counts it.
    cpu: f32,
    /// Physical footprint in bytes: Activity Monitor's Memory column.
    ram: u64,
    /// camilladsp's processing load in percent, while it runs.
    dsp: Option<f32>,
    /// (pid, CPU ns since its start) at the last sample.
    seen: Vec<(i32, u64)>,
    at: Option<Instant>,
    /// Percent of the whole Mac.
    sys_cpu: f32,
    /// Bytes, as Activity Monitor's Memory Used.
    mem_used: u64,
    mem_total: u64,
    /// Host CPU ticks at the last sample.
    ticks: Option<[u32; 4]>,
}

impl Usage {
    pub fn sample(&mut self, engine: Option<i32>, dsp: Option<f32>) {
        let elapsed = self.at.map(|t| t.elapsed());
        if elapsed.is_some_and(|e| e < EVERY) {
            return;
        }
        self.at = Some(Instant::now());
        self.dsp = dsp;
        self.ram = 0;
        let mut now = Vec::new();
        for pid in [Some(std::process::id() as i32), engine]
            .into_iter()
            .flatten()
        {
            if let Some((ns, bytes)) = process_usage(pid) {
                now.push((pid, ns));
                self.ram += bytes;
            }
        }
        self.cpu = elapsed.map_or(0.0, |e| cpu_percent(&self.seen, &now, e));
        self.seen = now;
        let ticks = host_cpu_ticks();
        self.sys_cpu = self
            .ticks
            .zip(ticks)
            .map_or(0.0, |(before, now)| host_cpu_percent(before, now));
        self.ticks = ticks;
        (self.mem_used, self.mem_total) = memory();
    }

    /// (label, text, fill 0..=1) for the whole Mac's CPU and RAM and the DSP load.
    pub fn gauges(&self) -> [(&'static str, String, f32); 3] {
        const GIB: f64 = (1u64 << 30) as f64;
        let fill = |f: f32| {
            if f.is_finite() {
                f.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        [
            (
                "CPU",
                format!("{:.0}%", self.sys_cpu),
                fill(self.sys_cpu / 100.0),
            ),
            (
                "RAM",
                format!(
                    "{:.1}/{:.0} GB",
                    self.mem_used as f64 / GIB,
                    self.mem_total as f64 / GIB
                ),
                fill((self.mem_used as f64 / self.mem_total as f64) as f32),
            ),
            (
                "DSP",
                self.dsp.map_or("–".into(), |d| format!("{d:.1}%")),
                fill(self.dsp.unwrap_or(0.0) / 100.0),
            ),
        ]
    }

    pub fn line(&self) -> String {
        self.gauges()
            .map(|(name, value, _)| format!("{name} {value}"))
            .join(" · ")
    }

    /// What CamillaTap and its engine cost by themselves.
    pub fn app_line(&self) -> String {
        format!("CamillaTap CPU {:.1}% · {} MB", self.cpu, self.ram >> 20)
    }
}

/// CPU use between two samples; a process missing from `before` counts from the next sample on.
fn cpu_percent(before: &[(i32, u64)], now: &[(i32, u64)], elapsed: Duration) -> f32 {
    let used: u64 = now
        .iter()
        .filter_map(|(pid, ns)| {
            let (_, old) = before.iter().find(|(p, _)| p == pid)?;
            Some(ns.saturating_sub(*old))
        })
        .sum();
    (used as f64 / elapsed.as_nanos() as f64 * 100.0) as f32
}

/// Busy share of all cores between two tick readings (user, system, idle, nice).
fn host_cpu_percent(before: [u32; 4], now: [u32; 4]) -> f32 {
    let d: [u64; 4] = std::array::from_fn(|i| u64::from(now[i].wrapping_sub(before[i])));
    let total: u64 = d.iter().sum();
    if total == 0 {
        return 0.0;
    }
    ((total - d[2]) as f64 / total as f64 * 100.0) as f32
}

/// `struct vm_statistics64` from <mach/vm_statistics.h>.
#[repr(C, align(8))]
#[derive(Default)]
struct VmStatistics64 {
    free_count: u32,
    active_count: u32,
    inactive_count: u32,
    wire_count: u32,
    zero_fill_count: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: u32,
    speculative_count: u32,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: u32,
    throttled_count: u32,
    external_page_count: u32,
    internal_page_count: u32,
    total_uncompressed_pages_in_compressor: u64,
    swapped_count: u64,
}

/// `rusage_info_v0` from <sys/resource.h>.
#[repr(C)]
#[derive(Default)]
struct RusageInfo {
    uuid: [u8; 16],
    user_time: u64,
    system_time: u64,
    pkg_idle_wkups: u64,
    interrupt_wkups: u64,
    pageins: u64,
    wired_size: u64,
    resident_size: u64,
    phys_footprint: u64,
    proc_start_abstime: u64,
    proc_exit_abstime: u64,
}

#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfo) -> i32;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: i32, info: *mut [u32; 4], count: *mut u32) -> i32;
    fn host_statistics64(host: u32, flavor: i32, info: *mut VmStatistics64, count: *mut u32)
    -> i32;
    fn sysconf(name: i32) -> isize;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_len: *mut usize,
        new: *mut c_void,
        new_len: usize,
    ) -> i32;
}

/// The whole Mac's CPU ticks since boot: user, system, idle, nice.
fn host_cpu_ticks() -> Option<[u32; 4]> {
    const HOST_CPU_LOAD_INFO: i32 = 3;
    let mut ticks = [0u32; 4];
    let mut count = 4;
    // SAFETY: the kernel writes at most `count` u32s into `ticks`
    let ok = unsafe {
        host_statistics(mach_host_self(), HOST_CPU_LOAD_INFO, &mut ticks, &mut count) == 0
    };
    ok.then_some(ticks)
}

/// (used, total) RAM of the Mac in bytes; 0 for whatever can't be read.
fn memory() -> (u64, u64) {
    const HOST_VM_INFO64: i32 = 4;
    const SC_PAGESIZE: i32 = 29;
    let mut vm = VmStatistics64::default();
    let mut count = (size_of::<VmStatistics64>() / size_of::<u32>()) as u32;
    let mut total = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: each call writes at most the size it's given into a matching struct or integer
    let (ok, page) = unsafe {
        sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut total).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        (
            host_statistics64(mach_host_self(), HOST_VM_INFO64, &mut vm, &mut count) == 0,
            sysconf(SC_PAGESIZE),
        )
    };
    let pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count))
        + u64::from(vm.wire_count)
        + u64::from(vm.compressor_page_count);
    let used = if ok {
        pages.saturating_mul(page.max(0) as u64)
    } else {
        0
    };
    (used, total)
}

/// (CPU ns since start, physical footprint in bytes); None once the process is gone.
fn process_usage(pid: i32) -> Option<(u64, u64)> {
    const RUSAGE_INFO_V0: i32 = 0;
    let mut r = RusageInfo::default();
    let mut tb = Timebase::default();
    // SAFETY: both calls only write the struct they're given, laid out as in the SDK headers
    let ok = unsafe {
        proc_pid_rusage(pid, RUSAGE_INFO_V0, &mut r) == 0 && mach_timebase_info(&mut tb) == 0
    };
    // the times are in mach ticks, which aren't nanoseconds on Apple silicon
    ok.then(|| {
        let ns =
            u128::from(r.user_time + r.system_time) * u128::from(tb.numer) / u128::from(tb.denom);
        (ns as u64, r.phys_footprint)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_counts_only_processes_seen_before() {
        let s = Duration::from_secs(2);
        let before = [(1, 1_000_000_000), (2, 500_000_000)];
        // pid 2 restarted as pid 3, whose lifetime total isn't use since the last sample
        let now = [(1, 1_100_000_000), (3, 900_000_000)];
        assert_eq!(cpu_percent(&before, &now, s), 5.0);
        assert_eq!(cpu_percent(&[], &now, s), 0.0);
    }

    #[test]
    fn process_usage_is_in_real_nanoseconds_and_bytes() {
        let me = std::process::id() as i32;
        let (before, ram) = process_usage(me).unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(100) {
            std::hint::spin_loop();
        }
        let used = process_usage(me).unwrap().0 - before;
        // raw mach ticks would read about 2.4 ms here
        assert!(used > 20_000_000, "{used} ns");
        assert!(ram > 1 << 20, "{ram} bytes");
        assert_eq!(process_usage(-1), None);
    }

    #[test]
    fn host_cpu_is_the_busy_share_of_all_ticks() {
        assert_eq!(host_cpu_percent([10, 10, 10, 10], [20, 15, 90, 15]), 20.0);
        // the u32 counters wrap
        assert_eq!(host_cpu_percent([u32::MAX, 0, 0, 0], [0, 0, 3, 0]), 25.0);
        assert_eq!(host_cpu_percent([1; 4], [1; 4]), 0.0);
    }

    #[test]
    fn memory_is_read_from_the_host() {
        assert_eq!(size_of::<VmStatistics64>(), 160);
        let (used, total) = memory();
        assert!(used > 1 << 30 && used < total, "{used} of {total}");
        assert!(host_cpu_ticks().is_some());
    }

    #[test]
    fn text_shows_a_dash_while_the_dsp_is_stopped() {
        let mut u = Usage {
            cpu: 2.84,
            ram: 92 << 20,
            dsp: Some(1.26),
            sys_cpu: 23.4,
            mem_used: 11 << 30,
            mem_total: 16 << 30,
            ..Usage::default()
        };
        assert_eq!(u.line(), "CPU 23% · RAM 11.0/16 GB · DSP 1.3%");
        assert_eq!(u.app_line(), "CamillaTap CPU 2.8% · 92 MB");
        assert_eq!(u.gauges()[1].2, 0.6875);
        u.dsp = None;
        assert_eq!(u.gauges()[2], ("DSP", "–".into(), 0.0));
        assert_eq!(Usage::default().gauges()[1].2, 0.0);
    }
}
