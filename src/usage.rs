//! CPU, memory and DSP load of CamillaTap and the camilladsp it spawned, for the menu bar.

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
    }

    /// Three short rows, so the menu bar item stays narrow next to the notch.
    pub fn title(&self) -> String {
        let dsp = self.dsp.map_or("–".into(), |d| format!("{d:.0}%"));
        format!("CPU {:.0}%\nRAM {}M\nDSP {dsp}", self.cpu, self.ram >> 20)
    }

    pub fn stats(&self) -> [(&'static str, String); 3] {
        [
            ("CPU", format!("{:.1}%", self.cpu)),
            ("RAM", format!("{} MB", self.ram >> 20)),
            ("DSP", self.dsp.map_or("–".into(), |d| format!("{d:.1}%"))),
        ]
    }

    pub fn line(&self) -> String {
        self.stats()
            .map(|(name, value)| format!("{name} {value}"))
            .join(" · ")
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
    fn text_shows_a_dash_while_the_dsp_is_stopped() {
        let mut u = Usage {
            cpu: 2.84,
            ram: 92 << 20,
            dsp: Some(1.26),
            ..Usage::default()
        };
        assert_eq!(u.title(), "CPU 3%\nRAM 92M\nDSP 1%");
        assert_eq!(u.line(), "CPU 2.8% · RAM 92 MB · DSP 1.3%");
        u.dsp = None;
        assert_eq!(u.title(), "CPU 3%\nRAM 92M\nDSP –");
    }
}
