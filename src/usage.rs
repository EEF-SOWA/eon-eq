//! CPU and memory of the whole Mac, plus CamillaTap's own and its camilladsp's DSP load, for the menu bar.

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Slow enough that reading the numbers doesn't show up in them.
pub const EVERY: Duration = Duration::from_secs(2);

pub struct Usage {
    /// Percent of one core, as Activity Monitor counts it.
    cpu: f32,
    /// Physical footprint in bytes: Activity Monitor's Memory column.
    ram: u64,
    /// camilladsp's processing load in percent, while it runs.
    dsp: Option<f32>,
    /// (pid, CPU ns since its start) at the last sample (at most self + engine).
    seen: [(i32, u64); 2],
    seen_len: usize,
    at: Option<Instant>,
    /// Percent of the whole Mac.
    sys_cpu: f32,
    /// Bytes, as Activity Monitor's Memory Used.
    mem_used: u64,
    mem_total: u64,
    /// Host CPU ticks at the last sample.
    ticks: Option<[u32; 4]>,
    // Pre-formatted outputs updated only once per EVERY, avoiding per-frame allocations.
    gauges: [(&'static str, String, f32); 3],
    line: String,
    app_line: String,
}

impl Default for Usage {
    fn default() -> Self {
        let mut u = Self {
            cpu: 0.0,
            ram: 0,
            dsp: None,
            seen: [(0, 0); 2],
            seen_len: 0,
            at: None,
            sys_cpu: 0.0,
            mem_used: 0,
            mem_total: 0,
            ticks: None,
            gauges: [
                ("CPU", String::new(), 0.0),
                ("RAM", String::new(), 0.0),
                ("DSP", String::new(), 0.0),
            ],
            line: String::new(),
            app_line: String::new(),
        };
        u.refresh_cache();
        u
    }
}

impl Usage {
    /// Refreshes cached metrics when `EVERY` has elapsed; returns true if a new sample was taken.
    pub fn sample(&mut self, engine: Option<i32>, dsp: Option<f32>) -> bool {
        let elapsed = self.at.map(|t| t.elapsed());
        if elapsed.is_some_and(|e| e < EVERY) {
            return false;
        }
        self.at = Some(Instant::now());
        self.dsp = dsp;
        self.ram = 0;
        let mut now = [(0i32, 0u64); 2];
        let mut len = 0;
        for pid in [Some(std::process::id() as i32), engine]
            .into_iter()
            .flatten()
        {
            if let Some((ns, bytes)) = process_usage(pid) {
                now[len] = (pid, ns);
                len += 1;
                self.ram += bytes;
            }
        }
        self.cpu = elapsed.map_or(0.0, |e| cpu_percent(&self.seen[..self.seen_len], &now[..len], e));
        self.seen = now;
        self.seen_len = len;
        let ticks = host_cpu_ticks();
        self.sys_cpu = self
            .ticks
            .zip(ticks)
            .map_or(0.0, |(before, now)| host_cpu_percent(before, now));
        self.ticks = ticks;
        (self.mem_used, self.mem_total) = memory();
        self.refresh_cache();
        true
    }

    pub fn next_sample_in(&self) -> Duration {
        self.at
            .map_or(Duration::ZERO, |t| EVERY.saturating_sub(t.elapsed()))
    }

    fn refresh_cache(&mut self) {
        const GIB: f64 = (1u64 << 30) as f64;
        let fill = |f: f32| {
            if f.is_finite() {
                f.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let cpu_s = format!("{:.0}%", self.sys_cpu);
        let ram_s = format!(
            "{:.1}/{:.0} GB",
            self.mem_used as f64 / GIB,
            self.mem_total as f64 / GIB
        );
        let dsp_s = self.dsp.map_or_else(|| "–".into(), |d| format!("{d:.1}%"));
        self.line = format!("CPU {cpu_s} · RAM {ram_s} · DSP {dsp_s}");
        self.app_line = format!("CamillaTap CPU {:.1}% · {} MB", self.cpu, self.ram >> 20);
        self.gauges = [
            ("CPU", cpu_s, fill(self.sys_cpu / 100.0)),
            (
                "RAM",
                ram_s,
                fill((self.mem_used as f64 / self.mem_total as f64) as f32),
            ),
            ("DSP", dsp_s, fill(self.dsp.unwrap_or(0.0) / 100.0)),
        ];
    }

    /// (label, text, fill 0..=1) for the whole Mac's CPU and RAM and the DSP load.
    pub fn gauges(&self) -> &[(&'static str, String, f32); 3] {
        &self.gauges
    }

    pub fn fills(&self) -> [f32; 3] {
        [self.gauges[0].2, self.gauges[1].2, self.gauges[2].2]
    }

    pub fn line(&self) -> &str {
        &self.line
    }

    /// What CamillaTap and its engine cost by themselves.
    pub fn app_line(&self) -> &str {
        &self.app_line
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
#[derive(Default, Clone, Copy)]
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

/// Cached process-lifetime host Mach port, avoiding repeated port refcount bumps and syscalls.
fn host_port() -> u32 {
    static HOST: OnceLock<u32> = OnceLock::new();
    // SAFETY: returns the process's host send right once for the lifetime of the process
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

/// Cached (total_ram_bytes, page_size_bytes): boot-time constants on macOS.
fn host_mem_constants() -> (u64, u64) {
    static CONSTS: OnceLock<(u64, u64)> = OnceLock::new();
    *CONSTS.get_or_init(|| {
        const SC_PAGESIZE: i32 = 29;
        let mut total = 0u64;
        let mut len = size_of::<u64>();
        // SAFETY: reads hw.memsize into total and _SC_PAGESIZE once
        let page = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut total).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            );
            sysconf(SC_PAGESIZE)
        };
        (total, page.max(0) as u64)
    })
}

fn timebase() -> Option<Timebase> {
    static TB: OnceLock<Option<Timebase>> = OnceLock::new();
    *TB.get_or_init(|| {
        let mut tb = Timebase::default();
        // SAFETY: writes one Timebase struct
        let ok = unsafe { mach_timebase_info(&mut tb) == 0 && tb.denom != 0 };
        ok.then_some(tb)
    })
}

/// The whole Mac's CPU ticks since boot: user, system, idle, nice.
fn host_cpu_ticks() -> Option<[u32; 4]> {
    const HOST_CPU_LOAD_INFO: i32 = 3;
    let mut ticks = [0u32; 4];
    let mut count = 4;
    // SAFETY: the kernel writes at most `count` u32s into `ticks`
    let ok =
        unsafe { host_statistics(host_port(), HOST_CPU_LOAD_INFO, &mut ticks, &mut count) == 0 };
    ok.then_some(ticks)
}

/// (used, total) RAM of the Mac in bytes; 0 for whatever can't be read.
fn memory() -> (u64, u64) {
    const HOST_VM_INFO64: i32 = 4;
    let (total, page) = host_mem_constants();
    let mut vm = VmStatistics64::default();
    let mut count = (size_of::<VmStatistics64>() / size_of::<u32>()) as u32;
    // SAFETY: writes at most `count` u32s into `vm`
    let ok = unsafe { host_statistics64(host_port(), HOST_VM_INFO64, &mut vm, &mut count) == 0 };
    let pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count))
        + u64::from(vm.wire_count)
        + u64::from(vm.compressor_page_count);
    let used = if ok { pages.saturating_mul(page) } else { 0 };
    (used, total)
}

/// (CPU ns since start, physical footprint in bytes); None once the process is gone.
fn process_usage(pid: i32) -> Option<(u64, u64)> {
    const RUSAGE_INFO_V0: i32 = 0;
    let tb = timebase()?;
    let mut r = RusageInfo::default();
    // SAFETY: writes one RusageInfo matching the SDK header layout
    let ok = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V0, &mut r) == 0 };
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
        u.refresh_cache();
        assert_eq!(u.line(), "CPU 23% · RAM 11.0/16 GB · DSP 1.3%");
        assert_eq!(u.app_line(), "CamillaTap CPU 2.8% · 92 MB");
        assert_eq!(u.gauges()[1].2, 0.6875);
        u.dsp = None;
        u.refresh_cache();
        assert_eq!(u.gauges()[2], ("DSP", "–".into(), 0.0));
        assert_eq!(Usage::default().gauges()[1].2, 0.0);
    }
}
