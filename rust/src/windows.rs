//! Native Windows message loop, OSD capsule and Win+Z interception.
//! Headless daemon without system tray; managed via CLI.
use crate::controller::{self, Command};
use anyhow::{Context, Result, bail};
use std::{
    cell::Cell,
    io::Read,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    ptr::{null, null_mut},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole},
        LibraryLoader::GetModuleHandleW,
        Registry::*,
        Threading::{
            CREATE_NO_WINDOW, CreateEventW, CreateMutexW, INFINITE, OpenEventW, OpenMutexW,
            OpenProcess, ResetEvent, SetEvent, WaitForSingleObject,
        },
    },
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const STATUS_MESSAGE: u32 = WM_APP + 2;
const RELEASE_SHA256_URL: &str =
    "https://github.com/Yakrel/ai-dikte/releases/download/latest/ai-dikte-windows.exe.sha256";
const RELEASE_EXE_URL: &str =
    "https://github.com/Yakrel/ai-dikte/releases/download/latest/ai-dikte-windows.exe";
const UPDATE_DIR_PREFIX: &str = "ai-dikte-update-";
const UPDATE_INITIAL_DELAY_SECS: u64 = 30;
const UPDATE_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

static COMMANDS: OnceLock<mpsc::Sender<Command>> = OnceLock::new();
static OSD_STATE: Mutex<(u32, String)> = Mutex::new((0x00A1E3A6, String::new()));
static DAEMON_BUSY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static OSD_HWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static CHORD: Cell<bool> = const { Cell::new(false) };
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn ensure_console() {
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

fn enqueue(command: Command) {
    if let Some(tx) = COMMANDS.get() {
        let _ = tx.try_send(command);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ChordAction {
    Pass,
    Consume,
    Toggle,
}

fn chord_event(
    active: &mut bool,
    down: bool,
    up: bool,
    win: bool,
    extra_modifiers: bool,
) -> ChordAction {
    if down && *active {
        ChordAction::Consume
    } else if down && win && !extra_modifiers {
        *active = true;
        ChordAction::Toggle
    } else if up && *active {
        *active = false;
        ChordAction::Consume
    } else {
        ChordAction::Pass
    }
}

unsafe extern "system" fn hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let key = &*(lp as *const KBDLLHOOKSTRUCT);
            if key.flags & LLKHF_INJECTED == 0 && key.vkCode == VK_Z as u32 {
                let down = wp == WM_KEYDOWN as usize || wp == WM_SYSKEYDOWN as usize;
                let up = wp == WM_KEYUP as usize || wp == WM_SYSKEYUP as usize;
                let win =
                    GetAsyncKeyState(VK_LWIN as i32) < 0 || GetAsyncKeyState(VK_RWIN as i32) < 0;
                let extra_modifiers = GetAsyncKeyState(VK_CONTROL as i32) < 0
                    || GetAsyncKeyState(VK_MENU as i32) < 0
                    || GetAsyncKeyState(VK_SHIFT as i32) < 0;
                let action = CHORD.with(|chord| {
                    let mut active = chord.get();
                    let action = chord_event(&mut active, down, up, win, extra_modifiers);
                    chord.set(active);
                    action
                });
                if action == ChordAction::Toggle {
                    // Suppress Windows 11 Snap Layouts popup.
                    let mut events: [INPUT; 2] = std::mem::zeroed();
                    for (index, event) in events.iter_mut().enumerate() {
                        event.r#type = INPUT_KEYBOARD;
                        event.Anonymous.ki = KEYBDINPUT {
                            wVk: 0xFC,
                            wScan: 0,
                            dwFlags: if index == 0 { 0 } else { KEYEVENTF_KEYUP },
                            time: 0,
                            dwExtraInfo: 0,
                        };
                    }
                    SendInput(2, events.as_ptr(), std::mem::size_of::<INPUT>() as i32);
                    enqueue(Command::Toggle);
                }
                if action != ChordAction::Pass {
                    return 1;
                }
            }
        }
        CallNextHookEx(null_mut(), code, wp, lp)
    }
}

unsafe extern "system" fn osd_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_TIMER => {
                ShowWindow(hwnd, SW_HIDE);
                KillTimer(hwnd, 1);
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);

                let mut rect: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rect);

                // Background: #181825 (BGR: 0x00251818)
                let bg_brush = CreateSolidBrush(0x00251818);
                FillRect(hdc, &rect, bg_brush);
                // Border: #313244 (BGR: 0x00443231)
                let border_pen = CreatePen(PS_SOLID, 1, 0x00443231);

                let old_brush = SelectObject(hdc, bg_brush);
                let old_pen = SelectObject(hdc, border_pen);

                RoundRect(hdc, rect.left, rect.top, rect.right, rect.bottom, 12, 12);

                SelectObject(hdc, old_brush);
                SelectObject(hdc, old_pen);
                DeleteObject(bg_brush);
                DeleteObject(border_pen);

                SetBkMode(hdc, TRANSPARENT as i32);

                let font_name = wide("Segoe UI");
                let font = CreateFontW(
                    -14,
                    0,
                    0,
                    0,
                    FW_BOLD as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    (DEFAULT_PITCH | FF_DONTCARE) as u32,
                    font_name.as_ptr(),
                );
                let old_font = SelectObject(hdc, font);

                let (dot_color, text) = OSD_STATE.lock().unwrap().clone();

                let wtext = wide(&text);
                let text_len = (wtext.len() - 1) as i32;
                let mut extent: SIZE = std::mem::zeroed();
                GetTextExtentPoint32W(hdc, wtext.as_ptr(), text_len, &mut extent);
                // Center the indicator + text as one group; long errors are
                // ellipsized inside the same padded area instead of overflowing.
                let dot_size = 8;
                let gap = 10;
                let padding = 16;
                let text_width = extent
                    .cx
                    .min((rect.right - rect.left - 2 * padding - dot_size - gap).max(0));
                let left = rect.left + (rect.right - rect.left - dot_size - gap - text_width) / 2;
                let dot_top = rect.top + (rect.bottom - rect.top - dot_size) / 2;
                let dot_brush = CreateSolidBrush(dot_color);
                let old_brush = SelectObject(hdc, dot_brush);
                let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
                Ellipse(hdc, left, dot_top, left + dot_size, dot_top + dot_size);
                SelectObject(hdc, old_brush);
                SelectObject(hdc, old_pen);
                DeleteObject(dot_brush);

                SetTextColor(hdc, 0x00F4D6CD);
                let mut text_rect = RECT {
                    left: left + dot_size + gap,
                    top: rect.top,
                    right: left + dot_size + gap + text_width,
                    bottom: rect.bottom,
                };
                DrawTextW(
                    hdc,
                    wtext.as_ptr(),
                    text_len,
                    &mut text_rect,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );

                SelectObject(hdc, old_font);
                DeleteObject(font);

                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, message, wp, lp),
        }
    }
}

unsafe extern "system" fn window(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match message {
            STATUS_MESSAGE => {
                let osd = OSD_HWND.with(|h| h.get());
                if !osd.is_null() {
                    InvalidateRect(osd, null(), 1);
                    ShowWindow(osd, SW_SHOWNOACTIVATE);
                    if wp > 0 {
                        SetTimer(osd, 1, wp as u32, None);
                    } else {
                        KillTimer(osd, 1);
                    }
                }
                0
            }
            WM_CLOSE => {
                enqueue(Command::Quit);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, message, wp, lp),
        }
    }
}

struct Resources {
    mutex: HANDLE,
    stop_event: HANDLE,
    ready_event: HANDLE,
    hook: HHOOK,
    window: HWND,
    osd: HWND,
}

impl Drop for Resources {
    fn drop(&mut self) {
        unsafe {
            if !self.hook.is_null() {
                UnhookWindowsHookEx(self.hook);
            }
            if !self.osd.is_null() {
                DestroyWindow(self.osd);
            }
            if !self.window.is_null() {
                DestroyWindow(self.window);
            }
            if !self.stop_event.is_null() {
                CloseHandle(self.stop_event);
            }
            if !self.ready_event.is_null() {
                CloseHandle(self.ready_event);
            }
            if !self.mutex.is_null() {
                CloseHandle(self.mutex);
            }
        }
    }
}

pub fn daemon() -> Result<()> {
    unsafe {
        let mutex = CreateMutexW(null(), 0, wide("Local\\AI-Dikte-Daemon").as_ptr());
        if mutex.is_null() {
            bail!("Cannot create daemon mutex");
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(mutex);
            bail!("AI Dikte background service is already running.");
        }
        let stop_event = CreateEventW(null(), 0, 0, wide("Local\\AI-Dikte-Daemon-Stop").as_ptr());
        if stop_event.is_null() {
            CloseHandle(mutex);
            bail!("Cannot create daemon stop event");
        }

        let mut resources = Resources {
            mutex,
            stop_event,
            ready_event: null_mut(),
            hook: null_mut(),
            window: null_mut(),
            osd: null_mut(),
        };
        resources.ready_event =
            CreateEventW(null(), 1, 0, wide("Local\\AI-Dikte-Daemon-Ready").as_ptr());
        if resources.ready_event.is_null() || ResetEvent(resources.ready_event) == 0 {
            bail!("Cannot create daemon readiness event");
        }

        let instance = GetModuleHandleW(null());
        let class_name = wide("AI-Dikte-Rust-Daemon");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&class);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("AI Dikte Daemon").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            bail!("Cannot create daemon message window");
        }
        resources.window = hwnd;

        // Register OSD floating capsule class and window
        let osd_class_name = wide("AI-Dikte-OSD");
        let osd_class = WNDCLASSW {
            lpfnWndProc: Some(osd_proc),
            hInstance: instance,
            lpszClassName: osd_class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&osd_class);

        let mut area: RECT = std::mem::zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) == 0 {
            area.right = 1920;
            area.bottom = 1080;
        }

        let osd_width = 240;
        let osd_height = 40;
        let osd_x = area.right - osd_width - 24;
        let osd_y = area.bottom - osd_height - 24;

        let osd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            osd_class_name.as_ptr(),
            wide("AI Dikte OSD").as_ptr(),
            WS_POPUP,
            osd_x,
            osd_y,
            osd_width,
            osd_height,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if osd.is_null() {
            bail!("Cannot create OSD capsule window");
        }
        resources.osd = osd;
        // RoundRect only rounds the paint; the native window must also be clipped
        // so its otherwise unpainted rectangular corners never cover the desktop.
        let region = CreateRoundRectRgn(0, 0, osd_width, osd_height, 12, 12);
        if region.is_null() {
            bail!("Cannot create rounded OSD region");
        }
        if SetWindowRgn(osd, region, 1) == 0 {
            DeleteObject(region);
            bail!("Cannot apply rounded OSD region");
        }
        // The window owns the region after a successful SetWindowRgn.
        OSD_HWND.with(|h| h.set(osd));

        let (tx, rx) = mpsc::channel(16);
        COMMANDS
            .set(tx)
            .map_err(|_| anyhow::anyhow!("Daemon already initialized"))?;

        resources.hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), instance, 0);
        if resources.hook.is_null() {
            bail!("Cannot install Win+Z keyboard hook");
        }

        let window_id = hwnd as usize;
        cleanup_stale_update_dirs();
        let runtime = tokio::runtime::Runtime::new()?;
        let worker = std::thread::spawn(move || {
            runtime.block_on(controller::run(rx, move |message| {
                let busy = message.starts_with("Recording") || message.starts_with("Finishing");
                DAEMON_BUSY.store(busy, Ordering::SeqCst);
                let (dot_color, display_text, auto_hide_ms) = if message.starts_with("Recording") {
                    (0x00A88BF3, "Listening...".to_string(), None)
                } else if message.starts_with("Finishing") {
                    (0x00AFE2F9, "Transcribing...".to_string(), None)
                } else if message == "Ready" {
                    (0x00A1E3A6, "Text inserted".to_string(), Some(1200))
                } else if message == "No speech detected" {
                    (0x00AFE2F9, "No speech detected".to_string(), Some(1500))
                } else if message.starts_with("Error:") {
                    (0x00A88BF3, error_display_text(message), Some(3500))
                } else {
                    (0x00A1E3A6, message.to_string(), Some(1500))
                };
                if let Ok(mut state) = OSD_STATE.lock() {
                    *state = (dot_color, display_text);
                }
                let hide_ms = auto_hide_ms.unwrap_or(0) as usize;
                PostMessageW(window_id as HWND, STATUS_MESSAGE, hide_ms, 0);
            }))
        });

        // Dedicated thread listening for stop event
        let stop_event_raw = stop_event as usize;
        let stop_waiter = std::thread::spawn(move || {
            if WaitForSingleObject(stop_event_raw as HANDLE, INFINITE) == WAIT_OBJECT_0 {
                PostMessageW(window_id as HWND, WM_CLOSE, 0, 0);
            }
        });

        let updater_stop = Arc::new((Mutex::new(false), Condvar::new()));
        if should_auto_update() {
            let stop_signal = Arc::clone(&updater_stop);
            std::thread::spawn(move || {
                run_auto_update_loop(stop_signal, window_id);
            });
        }

        let mut message: MSG = std::mem::zeroed();
        let loop_result = if SetEvent(resources.ready_event) == 0 {
            Err(anyhow::anyhow!("Cannot signal daemon readiness"))
        } else {
            loop {
                let result = GetMessageW(&mut message, null_mut(), 0, 0);
                if result == -1 {
                    break Err(anyhow::anyhow!(
                        "Daemon message loop failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if result == 0 {
                    break Ok(());
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        };
        {
            let (lock, cvar) = &*updater_stop;
            if let Ok(mut stopped) = lock.lock() {
                *stopped = true;
                cvar.notify_all();
            }
        }
        ResetEvent(resources.ready_event);
        // Wake and join the waiter before closing the handle it is waiting on.
        SetEvent(stop_event);
        let waiter_result = stop_waiter.join();

        if let Some(tx) = COMMANDS.get() {
            let _ = tx.blocking_send(Command::Quit);
        }
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Session worker panicked"))?;

        waiter_result.map_err(|_| anyhow::anyhow!("Stop-event worker panicked"))?;
        loop_result
    }
}

pub fn stop_daemon() -> Result<()> {
    unsafe {
        let event = OpenEventW(
            windows_sys::Win32::System::Threading::EVENT_MODIFY_STATE,
            0,
            wide("Local\\AI-Dikte-Daemon-Stop").as_ptr(),
        );
        if event.is_null() {
            bail!("AI Dikte background service is not running.");
        }
        let result = SetEvent(event);
        CloseHandle(event);
        if result == 0 {
            bail!("Cannot signal daemon stop event");
        }

        // Wait up to 3 seconds for the daemon to exit
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !running()? {
                return Ok(());
            }
        }
        bail!("Background service did not respond to stop signal.");
    }
}

fn installed_dir() -> Result<std::path::PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .context("LOCALAPPDATA is missing")?;
    if !root.is_absolute() {
        bail!("LOCALAPPDATA must be an absolute path");
    }
    Ok(root.join("Programs").join("AI-Dikte"))
}

pub fn installed_exe_path() -> Result<std::path::PathBuf> {
    Ok(installed_dir()?.join("ai-dikte.exe"))
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['\\', '/'])),
    }
}

pub fn is_running_from_installed_path() -> Result<bool> {
    let current = std::env::current_exe()?;
    let installed = installed_exe_path()?;
    Ok(installed.exists() && same_path(&current, &installed))
}

/// Prefer the canonical installed binary whenever it exists on disk so running a
/// downloaded copy never repoints sign-in startup or spawns the daemon from Downloads.
fn preferred_daemon_exe() -> Result<std::path::PathBuf> {
    let installed = installed_exe_path()?;
    if installed.is_file() {
        Ok(installed)
    } else {
        Ok(std::env::current_exe()?)
    }
}

pub fn set_startup(enabled: bool) -> Result<()> {
    let startup_value = if enabled {
        Some(wide(&format!(
            "\"{}\" daemon",
            preferred_daemon_exe()?.display()
        )))
    } else {
        None
    };
    unsafe {
        let mut key = null_mut();
        let result = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run").as_ptr(),
            0,
            null(),
            0,
            KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        );
        if result != ERROR_SUCCESS {
            bail!("Cannot open startup registry key ({result})");
        }
        let result = if enabled {
            let value = startup_value.as_ref().unwrap();
            RegSetValueExW(
                key,
                wide("AI-Dikte").as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(key, wide("AI-Dikte").as_ptr())
        };
        RegCloseKey(key);
        if result != ERROR_SUCCESS && !(result == ERROR_FILE_NOT_FOUND && !enabled) {
            bail!("Cannot update startup setting ({result})");
        }
        Ok(())
    }
}

pub fn startup_enabled() -> Result<bool> {
    let mut bytes = 0;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run").as_ptr(),
            wide("AI-Dikte").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut bytes,
        )
    };
    match result {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        _ => bail!("Cannot read startup setting ({result})"),
    }
}

pub fn running() -> Result<bool> {
    let handle = unsafe {
        OpenMutexW(
            0x00100000, // SYNCHRONIZE
            0,
            wide("Local\\AI-Dikte-Daemon").as_ptr(),
        )
    };
    if !handle.is_null() {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(true);
    }
    let error = unsafe { GetLastError() };
    if error == ERROR_FILE_NOT_FOUND {
        Ok(false)
    } else {
        bail!("Cannot inspect background app ({error})")
    }
}

pub fn ensure_background() -> Result<()> {
    let mut child = if running()? {
        None
    } else {
        Some(
            ProcessCommand::new(preferred_daemon_exe()?)
                .arg("daemon")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Cannot start background app")?,
        )
    };
    for _ in 0..50 {
        if daemon_ready()? {
            return Ok(());
        }
        if let Some(process) = &mut child
            && let Some(status) = process
                .try_wait()
                .context("Cannot inspect background app")?
        {
            if !running()? {
                bail!("Background app exited before becoming ready ({status})");
            }
            // Another concurrent starter may have won the singleton race.
            child = None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Some(mut child) = child {
        child
            .kill()
            .context("Cannot stop unresponsive background app")?;
        child
            .wait()
            .context("Cannot reap unresponsive background app")?;
    }
    bail!("Background app did not become ready within 5 seconds")
}

fn daemon_ready() -> Result<bool> {
    unsafe {
        let event = OpenEventW(
            0x00100000, // SYNCHRONIZE
            0,
            wide("Local\\AI-Dikte-Daemon-Ready").as_ptr(),
        );
        if event.is_null() {
            let error = GetLastError();
            if error == ERROR_FILE_NOT_FOUND {
                return Ok(false);
            }
            bail!("Cannot inspect background app readiness ({error})");
        }
        let result = WaitForSingleObject(event, 0);
        CloseHandle(event);
        match result {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => bail!("Cannot wait for background app readiness"),
        }
    }
}

fn error_display_text(message: &str) -> String {
    let detail = message.strip_prefix("Error:").unwrap_or(message);
    let end = detail
        .char_indices()
        .nth(34)
        .map_or(detail.len(), |(index, _)| index);
    format!("Error: {}", &detail[..end])
}

fn merge_user_path(current: &str, preferred: &str, remove: &[&str]) -> String {
    let mut parts = vec![preferred.to_string()];
    for raw in current.split(';') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = trimmed.trim_end_matches(['\\', '/']);
        let skip = std::iter::once(preferred)
            .chain(remove.iter().copied())
            .any(|candidate| norm.eq_ignore_ascii_case(candidate.trim_end_matches(['\\', '/'])));
        if !skip {
            parts.push(trimmed.to_string());
        }
    }
    parts.join(";")
}

fn ensure_user_path(preferred: &std::path::Path, remove: &[&std::path::Path]) -> Result<()> {
    let preferred_str = preferred
        .to_str()
        .context("Installation path is not valid UTF-8")?;
    let remove_strs: Vec<&str> = remove.iter().filter_map(|p| p.to_str()).collect();
    unsafe {
        let mut key = null_mut();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide("Environment").as_ptr(),
            0,
            null(),
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        );
        if status != ERROR_SUCCESS {
            bail!("Cannot open user Environment registry key ({status})");
        }

        let value_name = wide("Path");
        let mut value_type: u32 = REG_EXPAND_SZ;
        let mut bytes: u32 = 0;
        let query = RegQueryValueExW(
            key,
            value_name.as_ptr(),
            null_mut(),
            &mut value_type,
            null_mut(),
            &mut bytes,
        );
        let current = if query == ERROR_FILE_NOT_FOUND {
            value_type = REG_EXPAND_SZ;
            String::new()
        } else if query != ERROR_SUCCESS {
            RegCloseKey(key);
            bail!("Cannot read user PATH from registry ({query})");
        } else {
            let mut buf = vec![0u16; (bytes as usize / 2) + 1];
            let mut read_bytes = (buf.len() * 2) as u32;
            let query = RegQueryValueExW(
                key,
                value_name.as_ptr(),
                null_mut(),
                &mut value_type,
                buf.as_mut_ptr().cast(),
                &mut read_bytes,
            );
            if query != ERROR_SUCCESS {
                RegCloseKey(key);
                bail!("Cannot read user PATH buffer ({query})");
            }
            let len = (read_bytes as usize / 2).min(buf.len());
            let slice = &buf[..len];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            String::from_utf16_lossy(&slice[..end])
        };

        let updated = merge_user_path(&current, preferred_str, &remove_strs);
        let encoded = wide(&updated);
        let reg_type = if value_type == REG_SZ {
            REG_SZ
        } else {
            REG_EXPAND_SZ
        };
        let set = RegSetValueExW(
            key,
            value_name.as_ptr(),
            0,
            reg_type,
            encoded.as_ptr().cast(),
            (encoded.len() * 2) as u32,
        );
        RegCloseKey(key);
        if set != ERROR_SUCCESS {
            bail!("Cannot update user PATH in registry ({set})");
        }

        let env_wide = wide("Environment");
        let mut _result: usize = 0;
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_wide.as_ptr() as LPARAM,
            SMTO_ABORTIFHUNG,
            1000,
            &mut _result,
        );
    }
    Ok(())
}

fn write_command_launcher(install_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    let bin = install_dir.join("bin");
    std::fs::create_dir_all(&bin).context("Cannot create bin launcher directory")?;
    let launcher_path = bin.join("ai-dikte.cmd");
    let contents = "@echo off\r\n\"%~dp0..\\ai-dikte.exe\" %*\r\nexit /b %errorlevel%\r\n";
    std::fs::write(&launcher_path, contents).context("Cannot write ai-dikte.cmd launcher")?;
    Ok(bin)
}

/// Installs the currently running executable into `%LOCALAPPDATA%\Programs\AI-Dikte`
/// (if running from elsewhere) and repairs the CLI launcher, user PATH, sign-in
/// startup entry, and background service.
pub fn install_or_repair() -> Result<std::path::PathBuf> {
    let install_dir = installed_dir()?;
    let target_exe = install_dir.join("ai-dikte.exe");
    let current_exe = std::env::current_exe().context("Cannot resolve current executable path")?;

    if running()? {
        let _ = stop_daemon();
    }

    std::fs::create_dir_all(&install_dir).context("Cannot create installation directory")?;

    if !(target_exe.exists() && same_path(&current_exe, &target_exe)) {
        let staged = install_dir.join("ai-dikte.exe.new");
        std::fs::copy(&current_exe, &staged).with_context(|| {
            format!(
                "Cannot copy {} to {}",
                current_exe.display(),
                staged.display()
            )
        })?;
        let mut last_err = None;
        for _ in 0..20 {
            match std::fs::rename(&staged, &target_exe) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
        }
        if let Some(err) = last_err {
            let _ = std::fs::remove_file(&staged);
            return Err(err).with_context(|| {
                format!(
                    "Cannot replace {}; close any other running AI Dikte windows and retry",
                    target_exe.display()
                )
            });
        }
    }

    let bin_dir = write_command_launcher(&install_dir)?;
    ensure_user_path(&bin_dir, &[install_dir.as_path()])?;
    set_startup(true)?;

    // Start the daemon only when configuration + API key are already present;
    // otherwise the user is still pre-onboarding and `setup` will start it.
    if crate::diagnostics::check_daemon().is_ok() {
        ensure_background()?;
    }

    Ok(target_exe)
}

fn should_auto_update() -> bool {
    if std::env::var_os("AI_DIKTE_NO_AUTO_UPDATE").is_some() {
        return false;
    }
    is_running_from_installed_path().unwrap_or(false)
}

fn wait_or_stop(stop: &Arc<(Mutex<bool>, Condvar)>, duration: Duration) -> bool {
    let (lock, cvar) = &**stop;
    let Ok(guard) = lock.lock() else {
        return true;
    };
    if *guard {
        return true;
    }
    let Ok((guard, _)) = cvar.wait_timeout(guard, duration) else {
        return true;
    };
    *guard
}

fn run_auto_update_loop(stop: Arc<(Mutex<bool>, Condvar)>, window_id: usize) {
    if wait_or_stop(&stop, Duration::from_secs(UPDATE_INITIAL_DELAY_SECS)) {
        return;
    }
    cleanup_stale_update_dirs();
    loop {
        if let Ok(Some((staged, _remote_hash))) = stage_update_if_available() {
            while DAEMON_BUSY.load(Ordering::SeqCst) {
                if wait_or_stop(&stop, Duration::from_millis(500)) {
                    remove_staged_update(&staged);
                    return;
                }
            }
            if wait_or_stop(&stop, Duration::ZERO) {
                remove_staged_update(&staged);
                return;
            }
            let _ = crate::diagnostics::append(
                "Update available; replacing executable and restarting daemon",
            );
            if let Err(err) = spawn_apply_update(&staged) {
                remove_staged_update(&staged);
                let msg = format!("Error: Auto-update launch failed: {err:#}");
                let _ = crate::diagnostics::append(&msg);
            } else {
                unsafe {
                    PostMessageW(window_id as HWND, WM_CLOSE, 0, 0);
                }
                return;
            }
        }
        if wait_or_stop(&stop, Duration::from_secs(UPDATE_CHECK_INTERVAL_SECS)) {
            return;
        }
    }
}

fn parse_sha256_text(text: &str) -> Result<String> {
    let trimmed = text.trim();
    let token = trimmed.split_whitespace().next().unwrap_or("");
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Malformed SHA-256 checksum from release");
    }
    Ok(token.to_ascii_lowercase())
}

#[cfg(test)]
fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open {} for SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("Cannot read {} for SHA-256", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize_hex())
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    const H: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len += input.len() as u64;
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if input.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + input.len()].copy_from_slice(input);
                self.buffer_len += input.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&input[..need]);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
            input = &input[need..];
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len * 8;
        self.update(&[0x80]);
        let zero_pad = if self.buffer_len <= 56 {
            56 - self.buffer_len
        } else {
            120 - self.buffer_len
        };
        let zeros = [0u8; 64];
        let mut remaining = zero_pad;
        while remaining > 0 {
            let step = remaining.min(64);
            self.update(&zeros[..step]);
            remaining -= step;
        }
        self.update(&bit_len.to_be_bytes());
        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }
}

fn fetch_remote_sha256() -> Result<String> {
    let script = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $ProgressPreference = 'SilentlyContinue'; \
         $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec 15 \
         -Headers @{{'User-Agent'='ai-dikte-updater'}} -Uri '{RELEASE_SHA256_URL}'; \
         if ($r.Content -is [byte[]]) {{ [Text.Encoding]::UTF8.GetString($r.Content) }} \
         else {{ [string]$r.Content }}"
    );
    let output = ProcessCommand::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Cannot launch PowerShell to check GitHub release")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to fetch release checksum: {}", stderr.trim());
    }
    let body = String::from_utf8_lossy(&output.stdout);
    parse_sha256_text(&body)
}

fn download_release_exe(dest: &Path) -> Result<()> {
    let script = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $ProgressPreference = 'SilentlyContinue'; \
         Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 \
         -Headers @{{'User-Agent'='ai-dikte-updater'}} -Uri '{RELEASE_EXE_URL}' \
         -OutFile $env:AI_DIKTE_UPDATE_OUT; \
         Unblock-File -LiteralPath $env:AI_DIKTE_UPDATE_OUT -ErrorAction SilentlyContinue"
    );
    let output = ProcessCommand::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .env("AI_DIKTE_UPDATE_OUT", dest)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Cannot launch PowerShell to download update")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to download latest release: {}", stderr.trim());
    }
    Ok(())
}

fn verify_staged_exe(path: &Path, expected_sha256: &str) -> Result<()> {
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        bail!("Downloaded update SHA-256 mismatch (expected {expected_sha256}, got {actual})");
    }
    let status = ProcessCommand::new(path)
        .arg("--self-test")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("Cannot execute downloaded update self-test")?;
    if !status.success() {
        bail!("Downloaded update failed --self-test ({status})");
    }
    Ok(())
}

fn remove_staged_update(exe_path: &Path) {
    if let Some(dir) = exe_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn cleanup_stale_update_dirs() {
    let current = std::env::current_exe().ok();
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(UPDATE_DIR_PREFIX) || !path.is_dir() {
            continue;
        }
        if current.as_ref().is_some_and(|exe| exe.starts_with(&path)) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

pub fn check_for_update() -> Result<Option<String>> {
    let remote_hash = fetch_remote_sha256()?;
    let installed = installed_exe_path()?;
    if installed.is_file() {
        let local_hash = sha256_file(&installed)?;
        if local_hash.eq_ignore_ascii_case(&remote_hash) {
            return Ok(None);
        }
    }
    Ok(Some(remote_hash))
}

fn stage_update_if_available() -> Result<Option<(PathBuf, String)>> {
    let Some(remote_hash) = check_for_update()? else {
        return Ok(None);
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let dir_name = format!("{UPDATE_DIR_PREFIX}{}-{stamp}", std::process::id());
    let stage_dir = std::env::temp_dir().join(dir_name);
    std::fs::create_dir_all(&stage_dir).context("Cannot create update staging directory")?;
    let staged_exe = stage_dir.join("ai-dikte-windows.exe");
    let result = download_release_exe(&staged_exe)
        .and_then(|()| verify_staged_exe(&staged_exe, &remote_hash));
    if let Err(err) = result {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(err);
    }
    Ok(Some((staged_exe, remote_hash)))
}

fn spawn_apply_update(staged_exe: &Path) -> Result<()> {
    let pid = std::process::id().to_string();
    ProcessCommand::new(staged_exe)
        .args(["apply-update", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Cannot start update applier")?;
    Ok(())
}

pub fn update_now() -> Result<Option<String>> {
    let Some((staged_exe, remote_hash)) = stage_update_if_available()? else {
        return Ok(None);
    };
    if let Err(err) = spawn_apply_update(&staged_exe) {
        remove_staged_update(&staged_exe);
        return Err(err);
    }
    Ok(Some(remote_hash))
}

fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    if pid == 0 {
        return;
    }
    unsafe {
        let handle = OpenProcess(0x00100000, 0, pid);
        if !handle.is_null() {
            WaitForSingleObject(handle, timeout_ms);
            CloseHandle(handle);
        }
    }
}

pub fn apply_update(wait_pid: u32) -> Result<()> {
    wait_for_pid_exit(wait_pid, 10_000);
    let result = apply_update_inner();
    if let Err(err) = &result {
        let _ = crate::diagnostics::append(&format!("Error: Update apply failed: {err:#}"));
    }
    result
}

fn apply_update_inner() -> Result<()> {
    let install_dir = installed_dir()?;
    let target_exe = install_dir.join("ai-dikte.exe");
    let current_exe = std::env::current_exe().context("Cannot resolve staged executable path")?;
    if target_exe.exists() && same_path(&current_exe, &target_exe) {
        bail!("apply-update must be run from a staged executable");
    }

    if running()? {
        let _ = stop_daemon();
    }

    std::fs::create_dir_all(&install_dir).context("Cannot create installation directory")?;
    let staged_copy = install_dir.join("ai-dikte.exe.new");
    let backup = install_dir.join("ai-dikte.exe.bak");
    std::fs::copy(&current_exe, &staged_copy).context("Cannot stage new executable")?;
    if target_exe.exists() {
        let _ = std::fs::copy(&target_exe, &backup);
    }

    let mut last_err = None;
    for _ in 0..30 {
        match std::fs::rename(&staged_copy, &target_exe) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    if let Some(err) = last_err {
        let _ = std::fs::remove_file(&staged_copy);
        if !target_exe.exists() && backup.exists() {
            let _ = std::fs::rename(&backup, &target_exe);
        }
        return Err(err).context("Cannot replace installed ai-dikte.exe");
    }
    let _ = std::fs::remove_file(&backup);

    let bin_dir = write_command_launcher(&install_dir)?;
    ensure_user_path(&bin_dir, &[install_dir.as_path()])?;
    set_startup(true)?;

    if crate::diagnostics::check_daemon().is_ok() {
        ensure_background()?;
    }
    let _ = crate::diagnostics::append("Updated AI Dikte to latest build");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_error_messages_are_truncated_without_panicking() {
        let detail = "ş".repeat(40);
        let displayed = error_display_text(&format!("Error:{detail}"));
        assert_eq!(displayed, format!("Error: {}", "ş".repeat(34)));
        assert_eq!(error_display_text("Error:短い"), "Error: 短い");
    }

    #[test]
    fn win_released_before_z_does_not_leak_repeat_or_toggle_twice() {
        let mut active = false;
        assert_eq!(
            chord_event(&mut active, true, false, true, false),
            ChordAction::Toggle
        );
        for win in [true, false, false] {
            assert_eq!(
                chord_event(&mut active, true, false, win, false),
                ChordAction::Consume
            );
        }
        assert_eq!(
            chord_event(&mut active, false, true, false, false),
            ChordAction::Consume
        );
        assert_eq!(
            chord_event(&mut active, true, false, false, false),
            ChordAction::Pass
        );
        assert_eq!(
            chord_event(&mut active, false, true, false, false),
            ChordAction::Pass
        );
        assert_eq!(
            chord_event(&mut active, true, false, true, false),
            ChordAction::Toggle
        );
    }

    #[test]
    fn modified_win_z_passes_through_without_activating() {
        let mut active = false;
        assert_eq!(
            chord_event(&mut active, true, false, true, true),
            ChordAction::Pass
        );
        assert!(!active);
        assert_eq!(
            chord_event(&mut active, false, true, true, true),
            ChordAction::Pass
        );
        assert_eq!(
            chord_event(&mut active, true, false, true, false),
            ChordAction::Toggle
        );
    }

    #[test]
    fn modifiers_pressed_during_active_chord_do_not_leak_repeat_or_release() {
        let mut active = false;
        assert_eq!(
            chord_event(&mut active, true, false, true, false),
            ChordAction::Toggle
        );
        assert_eq!(
            chord_event(&mut active, true, false, true, true),
            ChordAction::Consume
        );
        assert_eq!(
            chord_event(&mut active, false, true, false, true),
            ChordAction::Consume
        );
        assert_eq!(
            chord_event(&mut active, true, false, true, true),
            ChordAction::Pass
        );
    }

    #[test]
    fn user_path_merge_prepends_bin_and_removes_duplicates_case_insensitively() {
        let merged = merge_user_path(
            r"C:\Windows\System32;c:\users\u\appdata\local\programs\ai-dikte\bin\;C:\Users\u\AppData\Local\Programs\AI-Dikte;C:\Tools",
            r"C:\Users\u\AppData\Local\Programs\AI-Dikte\bin",
            &[r"C:\Users\u\AppData\Local\Programs\AI-Dikte"],
        );
        assert_eq!(
            merged,
            r"C:\Users\u\AppData\Local\Programs\AI-Dikte\bin;C:\Windows\System32;C:\Tools"
        );
    }

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_file_matches_in_memory_digest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.bin");
        let payload = b"ai-dikte-update-payload-verification";
        std::fs::write(&file, payload).unwrap();
        assert_eq!(sha256_file(&file).unwrap(), sha256_bytes(payload));
    }

    #[test]
    fn parse_sha256_text_accepts_valid_and_rejects_malformed() {
        let valid = "740C3696E0868E8C684A27B2614C1D01D998715DA9F50E6F9723F9A4F9DE0495  ai-dikte-windows.exe\r\n";
        assert_eq!(
            parse_sha256_text(valid).unwrap(),
            "740c3696e0868e8c684a27b2614c1d01d998715da9f50e6f9723f9a4f9de0495"
        );
        assert!(parse_sha256_text("").is_err());
        assert!(parse_sha256_text("not-a-hash  ai-dikte-windows.exe").is_err());
        assert!(parse_sha256_text(&"z".repeat(64)).is_err());
    }
}
