use anyhow::Result;
use std::mem::size_of;
use std::path::Path;
use std::time::Instant;
use windows::core::HSTRING;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

pub fn get_private_memory_mb() -> Result<f64> {
    Ok(query_counters()?.PrivateUsage as f64 / (1024.0 * 1024.0))
}

pub fn get_working_set_mb() -> Result<f64> {
    Ok(query_counters()?.WorkingSetSize as f64 / (1024.0 * 1024.0))
}

pub fn get_free_disk_gb(dir: &Path) -> f64 {
    unsafe {
        let h = HSTRING::from(dir.as_os_str());
        let mut free_avail = 0u64;
        if GetDiskFreeSpaceExW(&h, Some(&mut free_avail), None, None).is_ok() {
            free_avail as f64 / (1024.0 * 1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

fn query_counters() -> Result<PROCESS_MEMORY_COUNTERS_EX> {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            pmc.cb,
        );
        if ok.as_bool() {
            Ok(pmc)
        } else {
            anyhow::bail!("K32GetProcessMemoryInfo failed")
        }
    }
}

pub struct ProcessCpuMeter {
    last_wall: Instant,
    last_proc_100ns: u64,
    num_cpus: f64,
}

impl ProcessCpuMeter {
    pub fn new() -> Self {
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        Self {
            last_wall: Instant::now(),
            last_proc_100ns: Self::read_proc_time_100ns(),
            num_cpus,
        }
    }

    pub fn sample_cpu_percent(&mut self) -> f64 {
        let now = Instant::now();
        let cur_proc = Self::read_proc_time_100ns();
        let wall_100ns = now.duration_since(self.last_wall).as_nanos() as f64 / 100.0;
        let proc_delta = cur_proc.saturating_sub(self.last_proc_100ns) as f64;
        self.last_wall = now;
        self.last_proc_100ns = cur_proc;
        if wall_100ns <= 0.0 {
            return 0.0;
        }
        ((proc_delta / wall_100ns) / self.num_cpus) * 100.0
    }

    fn read_proc_time_100ns() -> u64 {
        unsafe {
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .is_ok()
            {
                let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
                let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
                k + u
            } else {
                0
            }
        }
    }
}
