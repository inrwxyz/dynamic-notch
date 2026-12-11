use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, WebviewWindow};

static LOW_MEM_ACTIVE: AtomicBool = AtomicBool::new(false);
static VIEW_COMPACT: AtomicBool = AtomicBool::new(true);
static NEAR_ACTIVE: AtomicBool = AtomicBool::new(false);
static TRIM_PENDING: AtomicBool = AtomicBool::new(false);
const PREWARM_HALO_PX: f64 = 24.0;

// ---- Fixed window ---------------------------------------------------------------------------------
// The OS window is sized ONCE (big and transparent) at startup and never resized again, so it can not get
// out of step with the CSS animation (that mismatch was the shaking). Clicks outside the island must still
// reach the apps underneath, so a small watcher thread switches the window to "click-through" whenever the
// cursor is outside the island's rectangle (reported by the page through set_island_hit).
pub const FIXED_WIN_W: f64 = 820.0; // 548 x 140% (max UI scale) + room for the spring overshoot
pub const FIXED_WIN_H: f64 = 500.0; // tallest view (292) x 140% + room
static HIT: std::sync::Mutex<(f64, f64)> = std::sync::Mutex::new((316.0, 44.0));

#[tauri::command]
pub fn set_island_hit(width: f64, height: f64) {
    if let Ok(mut h) = HIT.lock() {
        *h = (width, height);
    }
}

// ---- Notch Companion: cursor + idle probe ----------------------------------------------------------------
// Returns [cursor_x, cursor_y, idle_ms]. The cursor is in WINDOW-relative logical px (same space as the page's
// getBoundingClientRect) because the island window is click-through outside the island and the page gets no
// mouse events there. idle_ms = time since the last keyboard / mouse input anywhere in Windows.
#[cfg(target_os = "windows")]
#[tauri::command]
pub fn pet_probe(window: tauri::WebviewWindow) -> Option<(f64, f64, u32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok()?; }
    let pos = window.outer_position().ok()?;
    let sf = window.scale_factor().ok()?;
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let _ = unsafe { GetLastInputInfo(&mut li) };
    let idle = if li.dwTime == 0 { 0 } else { unsafe { GetTickCount() }.wrapping_sub(li.dwTime) };
    Some(((p.x - pos.x) as f64 / sf, (p.y - pos.y) as f64 / sf, idle))
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
pub fn pet_probe() -> Option<(f64, f64, u32)> {
    None
}

#[cfg(target_os = "windows")]
pub fn start_hit_poller(window: WebviewWindow, win_logical_w: f64) {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
    let hwnd_val: isize = match window.hwnd() {
        Ok(h) => h.0 as isize,
        Err(_) => return,
    };
    std::thread::spawn(move || {
        let mut ignoring: Option<bool> = None;
        let mut was_near = false;
        loop {
            let (hw, hh) = HIT.lock().map(|g| *g).unwrap_or((316.0, 44.0));
            let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
            let mut p = POINT::default();
            let mut r = RECT::default();
            let ok = unsafe { GetCursorPos(&mut p).is_ok() && GetWindowRect(hwnd, &mut r).is_ok() };
            let mut near = false;
            if ok {
                let phys_w = (r.right - r.left) as f64;
                let scale = if win_logical_w > 0.0 { phys_w / win_logical_w } else { 1.0 };
                let cx = (r.left as f64 + r.right as f64) / 2.0;
                let left = cx - hw * scale / 2.0;
                let right = cx + hw * scale / 2.0;
                let top = r.top as f64;
                let bottom = top + hh * scale;
                let (px, py) = (p.x as f64, p.y as f64);
                let inside = px >= left && px <= right && py >= top && py <= bottom;
                let m = halo_margin_px(scale);
                near = px >= left - m && px <= right + m && py >= top - m && py <= bottom + m;
                let want_ignore = !inside;
                if ignoring != Some(want_ignore)
                    && window.set_ignore_cursor_events(want_ignore).is_ok()
                {
                    ignoring = Some(want_ignore);
                    // a click-through window gets no more mouse events, so tell the page where the pointer is
                    let _ = window.emit("island_pointer", !want_ignore);
                }
            }
            if near != was_near {
                was_near = near;
                NEAR_ACTIVE.store(near, Ordering::Release);
                if near {
                    // Pre-warm WebView2 as soon as the pointer enters the notch halo.
                    set_webview_low_memory(&window, false);
                } else if VIEW_COMPACT.load(Ordering::Acquire) {
                    set_webview_low_memory(&window, true);
                }
            }
            // fast while the cursor is around the island, relaxed (almost no CPU) everywhere else
            std::thread::sleep(Duration::from_millis(if near { 16 } else { 70 }));
        }
    });
}

#[cfg(not(target_os = "windows"))]
pub fn start_hit_poller(_window: WebviewWindow, _win_logical_w: f64) {}

// Centers the island at the top of its monitor. Returns false if no monitor is known yet
// (can happen right after boot), so the caller can retry.
pub fn place_island(window: &WebviewWindow, width: f64, height: f64) -> bool {
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());
    if let Some(monitor) = monitor {
        let scale = monitor.scale_factor();
        let screen_width = monitor.size().width as f64 / scale;
        let left = monitor.position().x as f64 / scale;
        let top = monitor.position().y as f64 / scale;
        let x = left + (screen_width - width) / 2.0;
        // Windows: size + position in ONE call. Two separate calls (set_size, then set_position) made the
        // pill jump sideways for a frame on every open/close, which looked like shaking left and right.
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
            };
            if let Ok(h) = window.hwnd() {
                let hwnd = HWND(h.0);
                let ok = unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND::default(),
                        (x * scale).round() as i32,
                        (top * scale).round() as i32,
                        (width * scale).round() as i32,
                        (height * scale).round() as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    )
                    .is_ok()
                };
                if ok {
                    return true;
                }
            }
        }
        let _ = window.set_size(LogicalSize::new(width, height));
        let _ = window.set_position(LogicalPosition::new(x, top));
        return true;
    }
    false
}

#[tauri::command]
pub fn focus_island(window: WebviewWindow) {
    let _ = window.set_focus();
}

#[tauri::command]
pub fn setup_shelf_drop(app: AppHandle) {
    crate::shelf::setup_shelf_drop(app);
}

#[cfg(target_os = "windows")]
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn trim_working_set() {}

pub(crate) fn dedupe_nonzero_pids(pids: Vec<u32>) -> Vec<u32> {
    let mut out = Vec::with_capacity(pids.len());
    for pid in pids {
        if pid != 0 && !out.contains(&pid) {
            out.push(pid);
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn trim_process_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, SetProcessWorkingSetSize, PROCESS_SET_QUOTA,
    };
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SET_QUOTA, false, pid) {
            let _ = SetProcessWorkingSetSize(h, usize::MAX, usize::MAX);
            let _ = CloseHandle(h);
        }
    }
}

/// Trims unused standby working-set pages for both the main process and its WebView2
/// browser/renderer/GPU subprocesses so memory returns to baseline quickly after closing menus.
#[cfg(target_os = "windows")]
pub fn trim_webview_and_self(window: &WebviewWindow) {
    trim_working_set();
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Environment8, ICoreWebView2_2,
    };
    let _ = window.with_webview(|wv| unsafe {
        let Ok(core) = wv.controller().CoreWebView2() else {
            return;
        };
        let mut raw_pids = Vec::new();
        let mut browser_pid: u32 = 0;
        if core.BrowserProcessId(&mut browser_pid).is_ok() && browser_pid != 0 {
            raw_pids.push(browser_pid);
        }
        if let Ok(wv2) = windows_core_062::Interface::cast::<ICoreWebView2_2>(&core) {
            if let Ok(env) = wv2.Environment() {
                if let Ok(env8) = windows_core_062::Interface::cast::<ICoreWebView2Environment8>(&env) {
                    if let Ok(list) = env8.GetProcessInfos() {
                        let mut count: u32 = 0;
                        if list.Count(&mut count).is_ok() {
                            for i in 0..count {
                                if let Ok(info) = list.GetValueAtIndex(i) {
                                    let mut pid: i32 = 0;
                                    if info.ProcessId(&mut pid).is_ok() && pid > 0 {
                                        raw_pids.push(pid as u32);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let pids = dedupe_nonzero_pids(raw_pids);
        if !pids.is_empty() {
            std::thread::spawn(move || {
                for pid in pids {
                    trim_process_pid(pid);
                }
            });
        }
    });
}

#[cfg(not(target_os = "windows"))]
pub fn trim_webview_and_self(_window: &WebviewWindow) {}

#[cfg(target_os = "windows")]
fn schedule_low_memory_trim(window: &WebviewWindow) {
    if TRIM_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let w = window.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(280));
        TRIM_PENDING.store(false, Ordering::Release);
        if LOW_MEM_ACTIVE.load(Ordering::Acquire) {
            trim_webview_and_self(&w);
        }
    });
}

/// Returns whether idle low-memory target should be engaged for the given view/hover state.
pub(crate) fn desired_low_memory(view_compact: bool, near: bool) -> bool {
    view_compact && !near
}

pub(crate) fn halo_margin_px(scale: f64) -> f64 {
    PREWARM_HALO_PX * scale.max(1.0)
}

#[cfg(target_os = "windows")]
pub fn set_webview_low_memory(window: &WebviewWindow, low: bool) {
    if LOW_MEM_ACTIVE.swap(low, Ordering::AcqRel) == low {
        return;
    }
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    let _ = window.with_webview(move |wv| unsafe {
        if let Ok(core) = wv.controller().CoreWebView2() {
            if let Ok(wv19) = windows_core_062::Interface::cast::<ICoreWebView2_19>(&core)
            {
                let level = if low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = wv19.SetMemoryUsageTargetLevel(level);
            }
        }
    });
    if low {
        schedule_low_memory_trim(window);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_webview_low_memory(_window: &WebviewWindow, _low: bool) {}

#[tauri::command]
pub fn set_idle_memory_mode(window: WebviewWindow, low: bool) {
    VIEW_COMPACT.store(low, Ordering::Release);
    let next_low = desired_low_memory(low, NEAR_ACTIVE.load(Ordering::Acquire));
    set_webview_low_memory(&window, next_low);
    if next_low {
        trim_working_set();
    }
}

#[cfg(test)]
mod tests {
    use super::{dedupe_nonzero_pids, desired_low_memory, halo_margin_px, PREWARM_HALO_PX};

    #[test]
    fn low_memory_engages_only_when_compact_and_pointer_not_near() {
        assert!(desired_low_memory(true, false));
        assert!(!desired_low_memory(true, true));
        assert!(!desired_low_memory(false, false));
        assert!(!desired_low_memory(false, true));
    }

    #[test]
    fn tight_hover_halo_and_pid_dedupe_behave_cleanly() {
        const { assert!(PREWARM_HALO_PX <= 32.0) };
        assert_eq!(halo_margin_px(1.5), PREWARM_HALO_PX * 1.5);
        assert_eq!(dedupe_nonzero_pids(vec![0, 42, 7, 42, 0, 99]), vec![42, 7, 99]);
    }
}
