//! Native Windows Event Watcher for Inex Island.
//!
//! Replaces polling with 100% native Windows event-driven callbacks:
//!   1. AddClipboardFormatListener    -> WM_CLIPBOARDUPDATE   (Clipboard Copy)
//!   2. WM_POWERBROADCAST             -> Power / Battery / Charger / Resume events
//!   3. SetWinEventHook               -> Fullscreen (Smart Mode) & Credential prompts
//!   4. EvtSubscribe (wevtapi)        -> Live WebAuthN (Passkey) & Biometric verification results
//!   5. WM_DISPLAYCHANGE              -> Fullscreen re-check after a resolution / monitor change
//!   6. WM_QUERYENDSESSION/ENDSESSION -> Windows shutting down / logging off
//!   7. RegisterPowerSettingNotification -> exact battery % and AC/DC source changes
//!
//! Result: 0.0% CPU when idle!

#![cfg(target_os = "windows")]

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowThreadProcessId,
};

#[link(name = "user32")]
extern "system" {
    fn AddClipboardFormatListener(hwnd: isize) -> i32;
    #[allow(dead_code)]
    fn RemoveClipboardFormatListener(hwnd: isize) -> i32;
    fn RegisterHotKey(hwnd: HWND, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: HWND, id: i32) -> i32;
    fn SetWinEventHook(
        event_min: u32,
        event_max: u32,
        hmod_win_event_proc: isize,
        pfn_win_event_proc: unsafe extern "system" fn(isize, u32, HWND, i32, i32, u32, u32),
        id_process: u32,
        id_thread: u32,
        dw_flags: u32,
    ) -> isize;
    fn UnhookWinEvent(h_win_event_hook: isize) -> i32;
    fn RegisterPowerSettingNotification(
        h_recipient: isize,
        power_setting_guid: *const windows::core::GUID,
        flags: u32,
    ) -> isize;
    fn GetAsyncKeyState(v_key: i32) -> i16;
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
    fn CloseDesktop(h_desktop: isize) -> i32;
    fn GetUserObjectInformationW(
        h_obj: isize,
        n_index: i32,
        pv_info: *mut u8,
        n_length: u32,
        lpn_length_needed: *mut u32,
    ) -> i32;
}

#[link(name = "wevtapi")]
extern "system" {
    fn EvtSubscribe(
        session: isize,
        signal_event: isize,
        channel_path: *const u16,
        query: *const u16,
        bookmark: isize,
        context: *const core::ffi::c_void,
        callback: unsafe extern "system" fn(u32, *const core::ffi::c_void, isize) -> u32,
        flags: u32,
    ) -> isize;
    fn EvtRender(
        context: isize,
        fragment: isize,
        flags: u32,
        buffer_size: u32,
        buffer: *mut u8,
        buffer_used: *mut u32,
        property_count: *mut u32,
    ) -> i32;
}

#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(
        hwnd: HWND,
        pfn_subclass: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT,
        u_id_subclass: usize,
        dw_ref_data: usize,
    ) -> BOOL;
    fn DefSubclassProc(hwnd: HWND, u_msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
}

const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const WM_HOTKEY: u32 = 0x0312;
const NOTES_HOTKEY_ID: i32 = 1;
const WM_POWERBROADCAST: u32 = 0x0218;
const PBT_APMPOWERSTATUSCHANGE: usize = 0x000A;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const PBT_APMRESUMESUSPEND: usize = 0x0007;

const PBT_POWERSETTINGCHANGE: u32 = 0x8013;
const DEVICE_NOTIFY_WINDOW_HANDLE: u32 = 0;
// GUID_BATTERY_PERCENTAGE_REMAINING / GUID_ACDC_POWER_SOURCE
const GUID_BATTERY_PERCENT: u128 = 0xa7ad8041_b45a_4cae_87a3_eecbb468a9e1;
const GUID_ACDC_SOURCE: u128 = 0x5d3e9a59_e9d5_4b00_a6bd_ff34ff516548;

const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MOVESIZESTART: u32 = 0x000A;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_HIDE: u32 = 0x8003;
const EVENT_OBJECT_LOCATIONCHANGE: u32 = 0x800B;
const OBJID_WINDOW: i32 = 0;
const WINEVENT_OUTOFCONTEXT: u32 = 0;
const WINEVENT_SKIPOWNPROCESS: u32 = 2;
const VK_ESCAPE: i32 = 0x1B;

static GLOBAL_APP: Mutex<Option<AppHandle>> = Mutex::new(None);
static WIN_HOOK: AtomicIsize = AtomicIsize::new(0);
// Bound strictly to the current foreground window's thread (see rehook_location)
static LOC_HOOK: AtomicIsize = AtomicIsize::new(0);
static OBJ_HOOK: AtomicIsize = AtomicIsize::new(0);
static EVT_SUBS: Mutex<[isize; 2]> = Mutex::new([0, 0]);
static KIND_BIO: u8 = 0;
static KIND_WEBAUTHN: u8 = 1;

static LAST_PROMPT: AtomicBool = AtomicBool::new(false);
static PROMPT_HWND: AtomicIsize = AtomicIsize::new(0);
static WEBAUTHN_DEPTH: AtomicUsize = AtomicUsize::new(0);
static LAST_FS: AtomicBool = AtomicBool::new(false);
static LAST_FS_HWND: AtomicIsize = AtomicIsize::new(0);
static SETTLE_PENDING: AtomicBool = AtomicBool::new(false);

/// Set by WM_QUERYENDSESSION (Windows is about to shut down / log off), cleared if it is cancelled.
pub static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Returns true only when the active input desktop is the unlocked interactive "Default" desktop
/// (never Winlogon / Lock Screen).
fn is_interactive_default_desktop() -> bool {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;
    unsafe {
        let h = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h == 0 {
            return false;
        }
        let mut buf = [0u16; 64];
        let mut needed: u32 = 0;
        let ok = GetUserObjectInformationW(
            h,
            UOI_NAME,
            buf.as_mut_ptr().cast::<u8>(),
            (buf.len() * 2) as u32,
            &mut needed,
        );
        let _ = CloseDesktop(h);
        if ok == 0 {
            return false;
        }
        let words = (needed as usize / 2).min(buf.len());
        let name = String::from_utf16_lossy(&buf[..words]);
        name.trim_end_matches('\0').eq_ignore_ascii_case("Default")
    }
}

/// Compute the fullscreen state of the foreground window and tell the UI only if it changed.
/// Called from the WinEvent hooks and WM_DISPLAYCHANGE (no polling timer).
fn recheck_fullscreen() {
    let (fs, fs_hwnd) = crate::sys_stats::foreground_is_fullscreen_hwnd();
    LAST_FS_HWND.store(if fs { fs_hwnd } else { 0 }, Ordering::Release);
    if LAST_FS.swap(fs, Ordering::AcqRel) != fs {
        if let Ok(guard) = GLOBAL_APP.lock() {
            if let Some(ref app) = *guard {
                let _ = app.emit("fullscreen-changed", serde_json::json!({ "is_fullscreen": fs }));
            }
        }
    }
}

/// Coalesced one-shot settle check (90ms, ZERO loop) so DWM window close/hide animations
/// never leave Smart Hide stuck after a fullscreen app exits directly.
fn schedule_fullscreen_settle() {
    if SETTLE_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(90));
        SETTLE_PENDING.store(false, Ordering::Release);
        recheck_fullscreen();
    });
}

pub(crate) fn parse_auth_event_xml(is_webauthn: bool, xml: &str) -> Option<(&'static str, &'static str)> {
    let start = xml.find("<EventID")?;
    let gt = xml[start..].find('>')? + start + 1;
    let end = xml[gt..].find("</EventID>")? + gt;
    let id: u32 = xml[gt..end].trim().parse().ok()?;

    if is_webauthn {
        match id {
            1000 | 1003 | 1020 | 1023 => Some(("webauthn", "start")),
            1001 | 1004 | 1021 | 1024 => Some(("webauthn", "ok")),
            1002 | 1005 | 1022 | 1025 => {
                let lower = xml.to_ascii_lowercase();
                let outcome = if lower.contains("800704c7") || lower.contains("cancel") {
                    "cancel"
                } else {
                    "fail"
                };
                Some(("webauthn", outcome))
            }
            _ => None,
        }
    } else {
        match id {
            1001 | 1004 => Some(("bio", "ok")),
            1000 | 1002 | 1003 | 1005 => Some(("bio", "fail")),
            _ => None,
        }
    }
}

fn dec_webauthn_depth() -> usize {
    let mut cur = WEBAUTHN_DEPTH.load(Ordering::Acquire);
    while cur > 0 {
        match WEBAUTHN_DEPTH.compare_exchange_weak(
            cur,
            cur - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(prev) => return prev,
            Err(next) => cur = next,
        }
    }
    0
}

unsafe extern "system" fn auth_evt_callback(
    action: u32,
    user_context: *const core::ffi::c_void,
    event: isize,
) -> u32 {
    const EVT_SUBSCRIBE_ACTION_DELIVER: u32 = 1;
    const EVT_RENDER_EVENT_XML: u32 = 1;
    if action != EVT_SUBSCRIBE_ACTION_DELIVER || user_context.is_null() || event == 0 {
        return 0;
    }
    let is_webauthn = *(user_context as *const u8) != 0;

    let mut used: u32 = 0;
    let mut props: u32 = 0;
    let _ = EvtRender(0, event, EVT_RENDER_EVENT_XML, 0, std::ptr::null_mut(), &mut used, &mut props);
    if used == 0 || used > 256 * 1024 {
        return 0;
    }
    let mut buf = vec![0u16; (used as usize / 2) + 2];
    let ok = EvtRender(
        0,
        event,
        EVT_RENDER_EVENT_XML,
        (buf.len() * 2) as u32,
        buf.as_mut_ptr().cast::<u8>(),
        &mut used,
        &mut props,
    );
    if ok == 0 {
        return 0;
    }
    let chars = (used as usize / 2).min(buf.len());
    let xml = String::from_utf16_lossy(&buf[..chars]);
    let Some((kind, outcome)) = parse_auth_event_xml(is_webauthn, &xml) else {
        return 0;
    };

    if !is_interactive_default_desktop() {
        if kind == "webauthn" && outcome != "start" {
            dec_webauthn_depth();
        }
        return 0;
    }

    if kind == "webauthn" {
        if outcome == "start" {
            WEBAUTHN_DEPTH.fetch_add(1, Ordering::AcqRel);
        } else {
            let prev = dec_webauthn_depth();
            if prev == 0 && !LAST_PROMPT.load(Ordering::Acquire) {
                return 0;
            }
        }
    } else if !LAST_PROMPT.load(Ordering::Acquire) && WEBAUTHN_DEPTH.load(Ordering::Acquire) == 0 {
        return 0;
    }

    if let Ok(guard) = GLOBAL_APP.lock() {
        if let Some(ref app) = *guard {
            let _ = app.emit(
                "native-auth-result",
                serde_json::json!({ "kind": kind, "outcome": outcome }),
            );
        }
    }
    0
}

fn setup_auth_event_subscriptions() {
    const EVT_SUBSCRIBE_TO_FUTURE_EVENTS: u32 = 1;
    let bio_ch: Vec<u16> = "Microsoft-Windows-Biometrics/Operational\0".encode_utf16().collect();
    let bio_q: Vec<u16> = "*[System[(EventID=1000 or EventID=1001 or EventID=1002 or EventID=1003 or EventID=1004 or EventID=1005)]]\0"
        .encode_utf16()
        .collect();
    let web_ch: Vec<u16> = "Microsoft-Windows-WebAuthN/Operational\0".encode_utf16().collect();
    let web_q: Vec<u16> = "*[System[(EventID=1000 or EventID=1001 or EventID=1002 or EventID=1003 or EventID=1004 or EventID=1005 or EventID=1020 or EventID=1021 or EventID=1022 or EventID=1023 or EventID=1024 or EventID=1025)]]\0"
        .encode_utf16()
        .collect();

    unsafe {
        let h_bio = EvtSubscribe(
            0,
            0,
            bio_ch.as_ptr(),
            bio_q.as_ptr(),
            0,
            (&KIND_BIO as *const u8).cast::<core::ffi::c_void>(),
            auth_evt_callback,
            EVT_SUBSCRIBE_TO_FUTURE_EVENTS,
        );
        let h_web = EvtSubscribe(
            0,
            0,
            web_ch.as_ptr(),
            web_q.as_ptr(),
            0,
            (&KIND_WEBAUTHN as *const u8).cast::<core::ffi::c_void>(),
            auth_evt_callback,
            EVT_SUBSCRIBE_TO_FUTURE_EVENTS,
        );
        if let Ok(mut subs) = EVT_SUBS.lock() {
            *subs = [h_bio, h_web];
        }
    }
}

fn emit_power() {
    if let Ok(guard) = GLOBAL_APP.lock() {
        if let Some(ref app) = *guard {
            let current = crate::sys_stats::battery_info();
            let _ = app.emit("power-changed", serde_json::json!({
                "battery_pct": current.0,
                "charging": current.1
            }));
        }
    }
}

unsafe extern "system" fn main_window_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _ref: usize,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            if let Ok(guard) = GLOBAL_APP.lock() {
                if let Some(ref app) = *guard {
                    let _ = app.emit("clipboard-copied", ());
                }
            }
        }
        WM_HOTKEY => {
            if wparam.0 == NOTES_HOTKEY_ID as usize {
                if let Ok(guard) = GLOBAL_APP.lock() {
                    if let Some(ref app) = *guard {
                        let _ = app.emit("notes-shortcut", ());
                    }
                }
            }
        }
        WM_POWERBROADCAST => {
            // PBT_APMPOWERSTATUSCHANGE: coarse change; PBT_POWERSETTINGCHANGE: exact % / AC-DC source
            if wparam.0 == PBT_APMPOWERSTATUSCHANGE || wparam.0 == PBT_POWERSETTINGCHANGE as usize {
                emit_power();
            } else if wparam.0 == PBT_APMRESUMEAUTOMATIC || wparam.0 == PBT_APMRESUMESUSPEND {
                if let Ok(guard) = GLOBAL_APP.lock() {
                    if let Some(ref app) = *guard {
                        let _ = app.emit("system-resumed", ());
                    }
                }
            }
        }
        WM_DISPLAYCHANGE => {
            recheck_fullscreen();
        }
        WM_QUERYENDSESSION => {
            SHUTTING_DOWN.store(true, Ordering::SeqCst);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // Windows is really shutting down: stop at once so no helper process starts now
                let app = GLOBAL_APP.lock().ok().and_then(|g| g.clone());
                if let Some(app) = app {
                    app.exit(0);
                }
            } else {
                SHUTTING_DOWN.store(false, Ordering::SeqCst); // the shutdown was cancelled
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// Bind lightweight window hooks strictly to the thread of the current foreground window.
unsafe fn rehook_location(hwnd: HWND) {
    let old_loc = LOC_HOOK.swap(0, Ordering::Relaxed);
    if old_loc != 0 {
        let _ = UnhookWinEvent(old_loc);
    }
    let old_obj = OBJ_HOOK.swap(0, Ordering::Relaxed);
    if old_obj != 0 {
        let _ = UnhookWinEvent(old_obj);
    }
    if hwnd == HWND::default() {
        return;
    }
    let mut pid = 0u32;
    let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if tid == 0 {
        return;
    }
    let h_loc = SetWinEventHook(
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_LOCATIONCHANGE,
        0,
        win_event_proc,
        0,
        tid,
        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
    );
    LOC_HOOK.store(h_loc, Ordering::Relaxed);

    let h_obj = SetWinEventHook(
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_HIDE,
        0,
        win_event_proc,
        0,
        tid,
        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
    );
    OBJ_HOOK.store(h_obj, Ordering::Relaxed);
}

unsafe fn sync_prompt_state(candidate: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let root = if candidate != HWND::default() {
        let r = GetAncestor(candidate, GA_ROOT);
        if r != HWND::default() { r } else { candidate }
    } else {
        candidate
    };
    let is_prompt = candidate != HWND::default()
        && (check_is_credential_prompt(candidate) || (root != candidate && check_is_credential_prompt(root)));
    if is_prompt {
        PROMPT_HWND.store(root.0 as isize, Ordering::Release);
    } else {
        PROMPT_HWND.store(0, Ordering::Release);
    }
    if LAST_PROMPT.swap(is_prompt, Ordering::AcqRel) != is_prompt {
        let canceled = !is_prompt && (GetAsyncKeyState(VK_ESCAPE) as u16 & 0x8000) != 0;
        if let Ok(guard) = GLOBAL_APP.lock() {
            if let Some(ref app) = *guard {
                let _ = app.emit(
                    "native-prompt-changed",
                    serde_json::json!({ "active": is_prompt, "canceled": canceled }),
                );
            }
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _h_hook: isize,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};

    if event == EVENT_OBJECT_DESTROY || event == EVENT_OBJECT_HIDE {
        if id_object != OBJID_WINDOW {
            return;
        }
        let h_val = hwnd.0 as isize;
        let fs_target = LAST_FS_HWND.load(Ordering::Acquire);
        if h_val == fs_target || LAST_FS.load(Ordering::Acquire) {
            recheck_fullscreen();
            schedule_fullscreen_settle();
        }
        let p_target = PROMPT_HWND.load(Ordering::Acquire);
        if LAST_PROMPT.load(Ordering::Acquire) && (h_val == p_target || h_val != 0) {
            let fg = GetForegroundWindow();
            if fg == HWND::default() || fg == hwnd || !check_is_credential_prompt(fg) {
                sync_prompt_state(if fg == hwnd { HWND::default() } else { fg });
            }
        }
        return;
    }

    // Ignore EVENT_OBJECT_SHOW (between DESTROY and HIDE) or non-window objects
    if event != EVENT_OBJECT_LOCATIONCHANGE
        && event != EVENT_SYSTEM_FOREGROUND
        && event != EVENT_SYSTEM_MINIMIZESTART
        && event != EVENT_SYSTEM_MINIMIZEEND
        && event != EVENT_SYSTEM_MOVESIZEEND
    {
        return;
    }

    // Fullscreen / maximized state of the foreground window changed (Smart Mode).
    if event == EVENT_OBJECT_LOCATIONCHANGE {
        if id_object != OBJID_WINDOW {
            return;
        }
        let fg = GetForegroundWindow();
        if fg == HWND::default() {
            if LAST_FS.load(Ordering::Acquire) {
                recheck_fullscreen();
            }
            return;
        }
        if hwnd != fg && GetAncestor(hwnd, GA_ROOT) != fg {
            return;
        }
        static LAST_LOC_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static LOC_CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let now_ms = LOC_CLOCK.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
        let prev_ms = LAST_LOC_MS.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev_ms) < 80 {
            return;
        }
        LAST_LOC_MS.store(now_ms, Ordering::Relaxed);
        recheck_fullscreen();
        return;
    }
    if event == EVENT_SYSTEM_MINIMIZESTART
        || event == EVENT_SYSTEM_MINIMIZEEND
        || event == EVENT_SYSTEM_MOVESIZEEND
    {
        let was_fs = LAST_FS.load(Ordering::Acquire);
        recheck_fullscreen();
        if was_fs && LAST_FS.load(Ordering::Acquire) {
            schedule_fullscreen_settle();
        }
        return;
    }

    // EVENT_SYSTEM_FOREGROUND: another window became active (or Desktop/None after close)
    let was_fs = LAST_FS.load(Ordering::Acquire);
    rehook_location(hwnd);
    recheck_fullscreen();
    if was_fs && (LAST_FS.load(Ordering::Acquire) || hwnd == HWND::default()) {
        schedule_fullscreen_settle();
    }
    crate::screentime::on_foreground(hwnd.0 as isize); // Screen Time: switch the app that is being timed
    sync_prompt_state(hwnd);
}

unsafe fn check_is_credential_prompt(hwnd: HWND) -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if hwnd == HWND::default() {
        return false;
    }
    let mut class_buf = [0u16; 128];
    let cn = GetClassNameW(hwnd, &mut class_buf);
    let class = String::from_utf16_lossy(&class_buf[..cn.max(0) as usize]).to_lowercase();

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let mut exe = String::new();
    if pid != 0 {
        if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok()
            {
                exe = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
            }
            let _ = CloseHandle(h);
        }
    }
    exe.ends_with("credentialuibroker.exe")
        || exe.ends_with("credwiz.exe")
        || exe.ends_with("consent.exe")
        || class.contains("credential dialog")
}

static ATTACHED_SUBCLASS: AtomicBool = AtomicBool::new(false);

fn attach_main_window_subclass(app: &AppHandle) -> bool {
    if ATTACHED_SUBCLASS.load(Ordering::Relaxed) {
        return true;
    }
    if let Some(window) = app.get_webview_window("main") {
        if let Ok(raw) = window.hwnd() {
            let hwnd_val = raw.0 as isize;
            let hwnd = HWND(hwnd_val as _);
            unsafe {
                let _ = AddClipboardFormatListener(hwnd_val);
                let ok = SetWindowSubclass(hwnd, main_window_subclass, 1001, 0);
                for g in [GUID_BATTERY_PERCENT, GUID_ACDC_SOURCE] {
                    let guid = windows::core::GUID::from_u128(g);
                    let _ = RegisterPowerSettingNotification(
                        hwnd_val,
                        &guid,
                        DEVICE_NOTIFY_WINDOW_HANDLE,
                    );
                }
                if ok.as_bool() {
                    ATTACHED_SUBCLASS.store(true, Ordering::Relaxed);
                    let sc = crate::notes::active_shortcut();
                    if let Some((mods, vk)) = parse_shortcut(&sc) {
                        let _ = RegisterHotKey(hwnd, NOTES_HOTKEY_ID, mods, vk);
                    }
                    return true;
                }
            }
        }
    }
    false
}

pub fn setup_native_events(app: AppHandle) {
    if let Ok(mut guard) = GLOBAL_APP.lock() {
        *guard = Some(app.clone());
    }

    let (init_fs, init_hwnd) = crate::sys_stats::foreground_is_fullscreen_hwnd();
    LAST_FS.store(init_fs, Ordering::Relaxed);
    LAST_FS_HWND.store(init_hwnd, Ordering::Relaxed);
    setup_auth_event_subscriptions();

    // Attach Subclass to Main Window for WTS & Clipboard messages on the UI thread
    let app_for_subclass = app.clone();
    let _ = app.run_on_main_thread(move || {
        attach_main_window_subclass(&app_for_subclass);
    });

    let app_clone = app.clone();
    std::thread::spawn(move || {
        // Wait briefly for main window to exist if not already attached
        for _ in 0..30 {
            if ATTACHED_SUBCLASS.load(Ordering::Relaxed) {
                break;
            }
            let app_retry = app_clone.clone();
            let _ = app_clone.run_on_main_thread(move || {
                attach_main_window_subclass(&app_retry);
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });

    // Run the WinEventHooks in a dedicated background thread with message loop
    std::thread::spawn(move || {
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, TranslateMessage, MSG,
            };

            let win_hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                0,
                win_event_proc,
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            WIN_HOOK.store(win_hook, Ordering::Relaxed);

            // window minimized / restored, and the foreground window moved or resized (F11, game fullscreen, maximize)
            let _ = SetWinEventHook(
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                0,
                win_event_proc,
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            let _ = SetWinEventHook(
                EVENT_SYSTEM_MOVESIZESTART,
                EVENT_SYSTEM_MOVESIZEEND,
                0,
                win_event_proc,
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            // follow the foreground window's position / size (F11, maximize, game fullscreen)
            rehook_location(windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow());

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let win = WIN_HOOK.swap(0, Ordering::Relaxed);
            if win != 0 {
                let _ = UnhookWinEvent(win);
            }
        }
    });
}

pub fn parse_shortcut(spec: &str) -> Option<(u32, u32)> {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_WIN: u32 = 0x0008;
    const MOD_NOREPEAT: u32 = 0x4000;

    let mut mods = MOD_NOREPEAT;
    let mut vk: Option<u32> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_uppercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" | "META" | "SUPER" => mods |= MOD_WIN,
            "SPACE" => vk = Some(0x20),
            "ENTER" | "RETURN" => vk = Some(0x0D),
            "TAB" => vk = Some(0x09),
            "INSERT" | "INS" => vk = Some(0x2D),
            "DELETE" | "DEL" => vk = Some(0x2E),
            s if s.len() == 1 => {
                let b = s.as_bytes()[0];
                if b.is_ascii_uppercase() || b.is_ascii_digit() {
                    vk = Some(b as u32);
                } else {
                    return None;
                }
            }
            s if s.starts_with('F') => {
                if let Ok(n) = s[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        vk = Some(0x6F + n);
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    let key = vk?;
    if (mods & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN)) == 0 {
        return None;
    }
    Some((mods, key))
}

pub fn set_notes_hotkey(app: &AppHandle, spec: &str) -> bool {
    let Some((mods, vk)) = parse_shortcut(spec) else {
        return false;
    };
    let Some(window) = app.get_webview_window("main") else {
        return false;
    };
    let Ok(raw) = window.hwnd() else {
        return false;
    };
    let hwnd_val = raw.0 as isize;
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    if app
        .run_on_main_thread(move || unsafe {
            let hwnd = HWND(hwnd_val as _);
            let _ = UnregisterHotKey(hwnd, NOTES_HOTKEY_ID);
            let ok = RegisterHotKey(hwnd, NOTES_HOTKEY_ID, mods, vk) != 0;
            let _ = tx.send(ok);
        })
        .is_err()
    {
        return false;
    }
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{parse_auth_event_xml, parse_shortcut};

    #[test]
    fn parses_standard_note_shortcuts() {
        let (m1, k1) = parse_shortcut("Ctrl+Alt+N").unwrap();
        assert_eq!(k1, b'N' as u32);
        assert_ne!(m1, 0);

        let (_, k2) = parse_shortcut("Ctrl+Shift+Space").unwrap();
        assert_eq!(k2, 0x20);

        let (_, k3) = parse_shortcut("Alt+F9").unwrap();
        assert_eq!(k3, 0x70 + 8);

        // Bare key without modifier is rejected for global hotkeys
        assert!(parse_shortcut("N").is_none());
        assert!(parse_shortcut("").is_none());
    }

    #[test]
    fn parses_biometric_and_webauthn_events() {
        let bio_ok = "<Event><System><EventID>1001</EventID></System></Event>";
        assert_eq!(parse_auth_event_xml(false, bio_ok), Some(("bio", "ok")));

        let bio_fail = "<Event><System><EventID>1002</EventID></System></Event>";
        assert_eq!(parse_auth_event_xml(false, bio_fail), Some(("bio", "fail")));

        let web_start = "<Event><System><EventID>1023</EventID></System></Event>";
        assert_eq!(parse_auth_event_xml(true, web_start), Some(("webauthn", "start")));

        let web_ok = "<Event><System><EventID>1024</EventID></System></Event>";
        assert_eq!(parse_auth_event_xml(true, web_ok), Some(("webauthn", "ok")));

        let web_cancel = "<Event><System><EventID>1025</EventID></System><EventData><Data Name='Error'>0x800704C7</Data></EventData></Event>";
        assert_eq!(parse_auth_event_xml(true, web_cancel), Some(("webauthn", "cancel")));

        let web_fail = "<Event><System><EventID>1005</EventID></System><EventData><Data Name='Error'>0x80090010</Data></EventData></Event>";
        assert_eq!(parse_auth_event_xml(true, web_fail), Some(("webauthn", "fail")));
    }
}
