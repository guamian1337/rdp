//! Lightweight process CPU% and working-set memory sampler (1 Hz, zero busy-wait).

use std::time::Instant;

/// Snapshot of current process resource consumption.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessSample {
    pub cpu_percent: f32,
    pub memory_mb: f32,
}

pub struct ProcessMonitor {
    last_wall: Instant,
    last_cpu_100ns: u64,
    num_cpus: f64,
}

impl ProcessMonitor {
    pub fn new() -> Self {
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0)
            .max(1.0);
        Self {
            last_wall: Instant::now(),
            last_cpu_100ns: read_process_cpu_time_100ns().unwrap_or(0),
            num_cpus,
        }
    }

    /// Samples CPU% (normalized across logical cores, 0..100%) and Working Set (MB)
    /// since the previous call.
    pub fn sample(&mut self) -> ProcessSample {
        let now = Instant::now();
        let wall_secs = now.duration_since(self.last_wall).as_secs_f64();
        let cur_cpu_100ns = read_process_cpu_time_100ns().unwrap_or(self.last_cpu_100ns);

        let cpu_percent = if wall_secs > 0.01 {
            let delta_cpu_secs = cur_cpu_100ns.saturating_sub(self.last_cpu_100ns) as f64 * 1e-7;
            ((delta_cpu_secs / (wall_secs * self.num_cpus)) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };

        self.last_wall = now;
        self.last_cpu_100ns = cur_cpu_100ns;

        let memory_mb = read_working_set_bytes().unwrap_or(0) as f32 / (1024.0 * 1024.0);

        ProcessSample {
            cpu_percent,
            memory_mb,
        }
    }
}

#[cfg(windows)]
fn read_process_cpu_time_100ns() -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();

    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .ok()?;
    }

    let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
    let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
    Some(k.saturating_add(u))
}

#[cfg(windows)]
fn read_working_set_bytes() -> Option<usize> {
    use std::mem::size_of;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };

    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .ok()?;
    }

    Some(pmc.WorkingSetSize)
}

#[cfg(not(windows))]
fn read_process_cpu_time_100ns() -> Option<u64> {
    None
}

#[cfg(not(windows))]
fn read_working_set_bytes() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_monitor_samples_valid_values() {
        let mut mon = ProcessMonitor::new();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sample = mon.sample();
        assert!(sample.cpu_percent.is_finite() && sample.cpu_percent >= 0.0);
        #[cfg(windows)]
        assert!(sample.memory_mb > 0.0);
    }
}
