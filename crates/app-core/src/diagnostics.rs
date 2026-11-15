//! Диагностика для smoke/bench: память процесса (Private Bytes, Working Set,
//! Peak). Никаких сторонних зависимостей уровня системы.

#[derive(Debug, Clone, Default)]
pub struct ProcessMemory {
    pub working_set_mb: f64,
    pub peak_working_set_mb: f64,
    pub private_mb: f64,
}

#[cfg(windows)]
pub fn process_memory() -> std::io::Result<ProcessMemory> {
    use windows_sys::Win32::System::ProcessStatus::GetProcessMemoryInfo;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[allow(non_snake_case)]
    #[repr(C)]
    struct PROCESS_MEMORY_COUNTERS_EX {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
    };
    let handle = unsafe { GetCurrentProcess() };
    let ok = unsafe { GetProcessMemoryInfo(handle, &mut pmc as *mut _ as *mut _, pmc.cb) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    const MB: f64 = 1024.0 * 1024.0;
    Ok(ProcessMemory {
        working_set_mb: pmc.WorkingSetSize as f64 / MB,
        peak_working_set_mb: pmc.PeakWorkingSetSize as f64 / MB,
        private_mb: pmc.PrivateUsage as f64 / MB,
    })
}

#[cfg(not(windows))]
pub fn process_memory() -> std::io::Result<ProcessMemory> {
    Ok(ProcessMemory::default())
}

pub fn pid() -> u32 {
    std::process::id()
}
