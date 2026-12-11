use serde::Serialize;

#[derive(Serialize)]
pub struct SysStats {
    pub ram_pct: u32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub cpu_pct: u32,
    pub gpu_pct: u32,
    pub disk_pct: u32,
    pub battery_pct: i32,
    pub charging: bool,
    pub wifi_name: String,
    pub wifi_signal: u32,
    pub wifi_on: bool,
    pub is_fullscreen: bool,
}

#[cfg(target_os = "windows")]
type CpuSnapshot = (std::time::Instant, u64, u64, u32);

#[cfg(target_os = "windows")]
static CPU_PREV: std::sync::Mutex<Option<CpuSnapshot>> = std::sync::Mutex::new(None);

const CPU_STALE_GAP: std::time::Duration = std::time::Duration::from_millis(2500);
const CPU_MIN_GAP: std::time::Duration = std::time::Duration::from_millis(80);
#[cfg(target_os = "windows")]
const CPU_PRIME_WAIT: std::time::Duration = std::time::Duration::from_millis(160);

// ---- Net speed for the "Net Speed" hover widget -------------------------------------------
// Bytes in/out of the real (hardware) adapters that are up, from the native IP Helper API.
// The island only calls get_net_speed while that widget is selected, so it costs nothing otherwise.
#[cfg(target_os = "windows")]
static NET_PREV: std::sync::Mutex<Option<(std::time::Instant, u64, u64)>> = std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
fn net_octets() -> (u64, u64) {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
    let (mut rx, mut tx) = (0u64, 0u64);
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        let _ = GetIfTable2(&mut table);
        if table.is_null() {
            return (0, 0);
        }
        let n = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), n);
        for r in rows {
            // OperStatus 1 = up. The first flag bit is HardwareInterface: it skips VPN, Hyper-V, WSL and loopback
            // adapters, so the same traffic is never counted twice.
            let hardware = (*(&r.InterfaceAndOperStatusFlags as *const _ as *const u8)) & 1 != 0;
            if r.OperStatus.0 == 1 && hardware {
                rx += r.InOctets;
                tx += r.OutOctets;
            }
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    (rx, tx)
}

// (download, upload) in bytes per second, averaged since the previous call.
#[tauri::command]
pub async fn get_net_speed() -> (u64, u64) {
    #[cfg(target_os = "windows")]
    {
        let (rx, tx) = net_octets();
        let now = std::time::Instant::now();
        let mut prev = NET_PREV.lock().unwrap_or_else(|e| e.into_inner());
        let out = match *prev {
            Some((t, prx, ptx)) => {
                let dt = now.duration_since(t).as_secs_f64();
                if (0.5..=10.0).contains(&dt) {
                    (
                        (rx.saturating_sub(prx) as f64 / dt) as u64,
                        (tx.saturating_sub(ptx) as f64 / dt) as u64,
                    )
                } else {
                    (0, 0) // first call or a long pause: no usable baseline yet
                }
            }
            None => (0, 0),
        };
        *prev = Some((now, rx, tx));
        out
    }
    #[cfg(not(target_os = "windows"))]
    (0, 0)
}

pub(crate) fn compute_cpu_percent(prev_idle: u64, prev_total: u64, idle: u64, total: u64) -> u32 {
    if prev_total == 0 || total <= prev_total {
        return 0;
    }
    let dt = total - prev_total;
    let di = idle.saturating_sub(prev_idle);
    ((100 * dt.saturating_sub(di) + dt / 2) / dt).min(100) as u32
}

pub(crate) fn should_prime_cpu_sample(elapsed: Option<std::time::Duration>) -> bool {
    match elapsed {
        None => true,
        Some(d) => d > CPU_STALE_GAP,
    }
}

pub(crate) fn within_cpu_min_gap(elapsed: std::time::Duration) -> bool {
    elapsed < CPU_MIN_GAP
}

#[cfg(target_os = "windows")]
fn read_cpu_times() -> (u64, u64) {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        let _ = GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user));
    }
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    (ft(idle), ft(kernel) + ft(user))
}

#[cfg(target_os = "windows")]
async fn sample_cpu_percent() -> u32 {
    let prev_state = *CPU_PREV.lock().unwrap_or_else(|e| e.into_inner());
    let elapsed = prev_state.map(|(t, _, _, _)| t.elapsed());

    if let Some((_, _, _, last_pct)) = prev_state {
        if let Some(el) = elapsed {
            if within_cpu_min_gap(el) {
                return last_pct;
            }
        }
    }

    if should_prime_cpu_sample(elapsed) {
        // Stale or first sample: take a fresh 160ms delta instead of averaging over idle minutes.
        let (bi, bt) = read_cpu_times();
        tokio::time::sleep(CPU_PRIME_WAIT).await;
        let (ci, ct) = read_cpu_times();
        let pct = compute_cpu_percent(bi, bt, ci, ct);
        *CPU_PREV.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::time::Instant::now(), ci, ct, pct));
        return pct;
    }

    let (_, pi, pt, _) = prev_state.expect("checked elapsed is Some");
    let (ci, ct) = read_cpu_times();
    let pct = compute_cpu_percent(pi, pt, ci, ct);
    *CPU_PREV.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((std::time::Instant::now(), ci, ct, pct));
    pct
}

#[cfg(target_os = "windows")]
mod gpu {
    use std::sync::Mutex;
    use windows::core::w;

    #[repr(C)]
    struct PdhFmtCountervalue {
        c_status: u32,
        _pad: u32,
        double_value: f64,
    }

    #[repr(C)]
    struct PdhFmtCountervalueItemW {
        sz_name: *mut u16,
        fmt_value: PdhFmtCountervalue,
    }

    #[link(name = "pdh")]
    extern "system" {
        fn PdhOpenQueryW(
            szDataSource: *const u16,
            dwUserData: usize,
            phQuery: *mut isize,
        ) -> u32;
        fn PdhAddEnglishCounterW(
            hQuery: isize,
            szFullCounterPath: *const u16,
            dwUserData: usize,
            phCounter: *mut isize,
        ) -> u32;
        fn PdhCollectQueryData(hQuery: isize) -> u32;
        fn PdhGetFormattedCounterArrayW(
            hCounter: isize,
            dwFormat: u32,
            lpdwBufferSize: *mut u32,
            lpdwItemCount: *mut u32,
            ItemBuffer: *mut u8,
        ) -> u32;
        fn PdhCloseQuery(hQuery: isize) -> u32;
    }

    struct GpuQuery {
        query: isize,
        counter: isize,
        last_success: std::time::Instant,
    }

    static GPU_STATE: Mutex<Option<GpuQuery>> = Mutex::new(None);

    const PDH_FMT_DOUBLE: u32 = 0x00000200;

    pub fn percent() -> u32 {
        let mut state = match GPU_STATE.lock() {
            Ok(s) => s,
            Err(_) => return 0,
        };

        let now = std::time::Instant::now();
        let need_reopen = match &*state {
            Some(q) => now.duration_since(q.last_success).as_secs() > 180,
            None => true,
        };

        if need_reopen {
            if let Some(old) = state.take() {
                unsafe { PdhCloseQuery(old.query); }
            }
            let mut q: isize = 0;
            let mut c: isize = 0;
            unsafe {
                if PdhOpenQueryW(std::ptr::null(), 0, &mut q) == 0 {
                    let path = w!("\\GPU Engine(*)\\Utilization Percentage");
                    if PdhAddEnglishCounterW(q, path.as_ptr(), 0, &mut c) == 0 {
                        PdhCollectQueryData(q);
                        *state = Some(GpuQuery {
                            query: q,
                            counter: c,
                            last_success: now,
                        });
                        return 0; // Baseline initialized
                    } else {
                        PdhCloseQuery(q);
                    }
                }
            }
            return 0;
        }

        let q_ref = match state.as_mut() {
            Some(q) => q,
            None => return 0,
        };

        unsafe {
            if PdhCollectQueryData(q_ref.query) != 0 {
                if let Some(old) = state.take() {
                    PdhCloseQuery(old.query);
                }
                return 0;
            }

            let mut buf_size: u32 = 0;
            let mut item_count: u32 = 0;
            let _ = PdhGetFormattedCounterArrayW(
                q_ref.counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                std::ptr::null_mut(),
            );

            if buf_size == 0 || item_count == 0 {
                return 0;
            }

            let mut buf: Vec<u8> = vec![0u8; buf_size as usize];
            let status = PdhGetFormattedCounterArrayW(
                q_ref.counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                buf.as_mut_ptr(),
            );

            if status != 0 {
                return 0;
            }

            q_ref.last_success = now;

            let item_size = std::mem::size_of::<PdhFmtCountervalueItemW>();
            let mut total_pct = 0.0f64;

            for i in 0..(item_count as usize) {
                let offset = i * item_size;
                if offset + item_size <= buf.len() {
                    let item = &*(buf.as_ptr().add(offset) as *const PdhFmtCountervalueItemW);
                    if item.fmt_value.c_status == 0 {
                        total_pct += item.fmt_value.double_value;
                    }
                }
            }

            total_pct.round().clamp(0.0, 100.0) as u32
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod gpu {
    pub fn percent() -> u32 {
        0
    }
}

#[cfg(target_os = "windows")]
fn disk_percent() -> u32 {
    use windows::core::w;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    unsafe {
        let _ = GetDiskFreeSpaceExW(
            w!("C:\\"),
            Some(&mut avail),
            Some(&mut total),
            Some(&mut free),
        );
    }
    (free * 100)
        .checked_div(total)
        .map_or(0, |pct| 100u64.saturating_sub(pct) as u32)
}

#[cfg(target_os = "windows")]
pub fn battery_info() -> (i32, bool) {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut st = SYSTEM_POWER_STATUS::default();
    unsafe {
        let _ = GetSystemPowerStatus(&mut st);
    }
    let pct = if st.BatteryLifePercent == 255 {
        -1
    } else {
        st.BatteryLifePercent as i32
    };
    (pct, st.ACLineStatus == 1)
}

#[cfg(target_os = "windows")]
#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(
        hwnd: windows::Win32::Foundation::HWND,
        dw_attribute: u32,
        pv_attribute: *mut core::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;
}

#[cfg(target_os = "windows")]
fn dwm_is_cloaked(hwnd: windows::Win32::Foundation::HWND) -> bool {
    const DWMWA_CLOAKED: u32 = 14;
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<core::ffi::c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr >= 0 && cloaked != 0
}

pub(crate) fn window_state_blocks_notch(
    visible: bool,
    iconic: bool,
    cloaked: bool,
    zoomed: bool,
    rect: (i32, i32, i32, i32),
    mon: (i32, i32, i32, i32),
) -> bool {
    if !visible || iconic || cloaked {
        return false;
    }
    if zoomed {
        return true;
    }
    rect.0 <= mon.0 && rect.1 <= mon.1 && rect.2 >= mon.2 && rect.3 >= mon.3
}

// Smart Mode Check: Returns true + HWND if the active foreground window is visible, uncloaked,
// un-minimized, and Maximized (IsZoomed) OR Fullscreen.
#[cfg(target_os = "windows")]
pub fn foreground_is_fullscreen_hwnd() -> (bool, isize) {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == HWND::default()
            || !IsWindow(hwnd).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || dwm_is_cloaked(hwnd)
        {
            return (false, 0);
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class);
        let name = String::from_utf16_lossy(&class[..n.max(0) as usize]);
        if matches!(
            name.as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Windows.UI.Core.CoreWindow"
                | "XamlExplorerHostIslandWindow"
                | "Shell_InputSwitchTopLevel"
                | "MultitaskingViewFrame"
        ) {
            return (false, 0);
        }
        // Ignore our own Island or Settings window, or screenshot clipping overlays
        let mut title_buf = [0u16; 64];
        let tn = GetWindowTextW(hwnd, &mut title_buf);
        let title = String::from_utf16_lossy(&title_buf[..tn.max(0) as usize]);
        let title_lower = title.to_lowercase();
        if title.contains("Dynamic Notch")
            || title.contains("Inex Island")
            || title_lower.contains("snipping")
            || title_lower.contains("screen clipping")
            || title_lower.contains("snip & sketch")
            || title_lower.contains("screenshot")
        {
            return (false, 0);
        }

        // Check process image name to never hide during screenshots or for our own app
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            use windows::core::PWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            };
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 260];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(
                    h,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
                .is_ok()
                {
                    let exe = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
                    if exe.ends_with("snippingtool.exe")
                        || exe.ends_with("screenclippinghost.exe")
                        || exe.contains("screensketch")
                        || exe.ends_with("sharex.exe")
                        || exe.ends_with("lightshot.exe")
                        || exe.ends_with("flameshot.exe")
                        || exe.ends_with("dynamic-notch.exe")
                        || exe.ends_with("inex-island.exe")
                    {
                        let _ = CloseHandle(h);
                        return (false, 0);
                    }
                }
                let _ = CloseHandle(h);
            }
        }

        let zoomed = IsZoomed(hwnd).as_bool();
        let mut r = RECT::default();
        if !zoomed && GetWindowRect(hwnd, &mut r).is_err() {
            return (false, 0);
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !zoomed && !GetMonitorInfoW(monitor, &mut mi).as_bool() {
            return (false, 0);
        }
        let blocks = window_state_blocks_notch(
            true,
            false,
            false,
            zoomed,
            (r.left, r.top, r.right, r.bottom),
            (
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            ),
        );
        (blocks, if blocks { hwnd.0 as isize } else { 0 })
    }
}

#[cfg(target_os = "windows")]
pub fn foreground_is_fullscreen() -> bool {
    foreground_is_fullscreen_hwnd().0
}

// Only the figures Windows cannot push (it has no "CPU % changed" event): sampled, and only while
// a load widget is on screen. Battery, Wi-Fi and fullscreen are NOT read here: they arrive as events.
#[derive(Serialize)]
pub struct SysLoad {
    pub ram_pct: u32,
    pub ram_used_gb: f32,
    pub cpu_pct: u32,
    pub gpu_pct: u32,
    pub disk_pct: u32,
}

#[allow(unused_assignments)]
#[tauri::command]
pub async fn get_sys_load(want_gpu: Option<bool>, want_disk: Option<bool>) -> SysLoad {
    let want_gpu = want_gpu.unwrap_or(false);
    let want_disk = want_disk.unwrap_or(false);
    let (mut ram_pct, mut cpu_pct, mut gpu_pct, mut disk_pct) = (0, 0, 0, 0);
    let mut ram_used_gb = 0.0f32;
    #[cfg(target_os = "windows")]
    {
        cpu_pct = sample_cpu_percent().await;
        unsafe {
            use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
            let mut mem = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            if GlobalMemoryStatusEx(&mut mem).is_ok() {
                ram_pct = mem.dwMemoryLoad;
                ram_used_gb = ((mem.ullTotalPhys - mem.ullAvailPhys) as f64 / 1_073_741_824.0) as f32;
            }
            if want_gpu {
                gpu_pct = gpu::percent();
            }
            if want_disk {
                disk_pct = disk_percent();
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (&mut ram_pct, &mut cpu_pct, &mut gpu_pct, &mut disk_pct, want_gpu, want_disk);
    SysLoad { ram_pct, ram_used_gb, cpu_pct, gpu_pct, disk_pct }
}

#[allow(unused_assignments)]
#[tauri::command]
pub async fn get_sys_stats(want_gpu: Option<bool>, want_disk: Option<bool>) -> SysStats {
    let want_gpu = want_gpu.unwrap_or(false);
    let want_disk = want_disk.unwrap_or(false);
    let mut ram_pct = 0;
    let (mut ram_used_gb, mut ram_total_gb) = (0.0f32, 0.0f32);
    let (mut cpu_pct, mut gpu_pct, mut disk_pct, mut battery_pct, mut charging) = (0, 0, 0, -1, false);
    let mut is_fullscreen = false;
    #[cfg(target_os = "windows")]
    {
        cpu_pct = sample_cpu_percent().await;
        unsafe {
            use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
            let mut mem = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            if GlobalMemoryStatusEx(&mut mem).is_ok() {
                ram_pct = mem.dwMemoryLoad;
                let total = mem.ullTotalPhys as f64;
                let avail = mem.ullAvailPhys as f64;
                ram_total_gb = (total / 1_073_741_824.0) as f32;
                ram_used_gb = ((total - avail) / 1_073_741_824.0) as f32;
            }
            if want_gpu {
                gpu_pct = gpu::percent();
            }
            if want_disk {
                disk_pct = disk_percent();
            }
            (battery_pct, charging) = battery_info();
            is_fullscreen = foreground_is_fullscreen();
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (want_gpu, want_disk);

    // Wi-Fi name + signal straight from the native WLAN API (no netsh process any more)
    let mut wifi_name = String::from("Not connected");
    let wifi_on = true;
    let mut wifi_signal: u32 = 0;
    if crate::wifi::is_running() && !crate::startup::system_shutting_down() {
        if let Some((name, sig)) = crate::live::wifi_now() {
            wifi_name = name;
            wifi_signal = sig;
        }
    }

    SysStats {
        ram_pct,
        ram_used_gb,
        ram_total_gb,
        cpu_pct,
        gpu_pct,
        disk_pct,
        battery_pct,
        charging,
        wifi_name,
        wifi_signal,
        wifi_on,
        is_fullscreen,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_cpu_percent, should_prime_cpu_sample, window_state_blocks_notch,
        within_cpu_min_gap,
    };
    use std::time::Duration;

    #[test]
    fn computes_rounded_cpu_percentage() {
        assert_eq!(compute_cpu_percent(0, 0, 100, 200), 0);
        assert_eq!(compute_cpu_percent(500, 1000, 500, 1000), 0);
        assert_eq!(compute_cpu_percent(500, 1000, 750, 2000), 75);
        assert_eq!(compute_cpu_percent(100, 1000, 100, 2000), 100);
        assert_eq!(compute_cpu_percent(100, 1000, 1100, 2000), 0);
    }

    #[test]
    fn primes_when_previous_sample_missing_or_stale() {
        assert!(should_prime_cpu_sample(None));
        assert!(should_prime_cpu_sample(Some(Duration::from_secs(6))));
        assert!(!should_prime_cpu_sample(Some(Duration::from_millis(1000))));
        assert!(within_cpu_min_gap(Duration::from_millis(20)));
        assert!(!within_cpu_min_gap(Duration::from_millis(120)));
    }

    #[test]
    fn hidden_minimized_or_cloaked_windows_never_block_smart_notch() {
        let full = (0, 0, 1920, 1080);
        let normal = (100, 100, 800, 600);
        assert!(window_state_blocks_notch(true, false, false, true, normal, full));
        assert!(window_state_blocks_notch(true, false, false, false, full, full));
        assert!(!window_state_blocks_notch(true, false, false, false, normal, full));
        assert!(!window_state_blocks_notch(false, false, false, true, full, full));
        assert!(!window_state_blocks_notch(true, true, false, true, full, full));
        assert!(!window_state_blocks_notch(true, false, true, true, full, full));
    }
}
