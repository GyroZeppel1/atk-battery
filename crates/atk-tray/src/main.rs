#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Tray + panel front end. Single instance, one worker thread, all UI work on
//! the message thread. Zero third-party crates.

mod icon;
mod paint;
mod settings;
mod winui;

use atk_core::win::{wide, HANDLE};
use atk_core::{scan, DeviceReading, Power, ScanOptions};
use std::collections::HashMap;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use winui::*;

const CLASS_NAME: &str = "AtkBatteryPanel";
const TITLE: &str = "ATK 电量";
const TRAY_ID: u32 = 1;
const IDC_ARROW: usize = 32512;

const ID_OPEN: usize = 1;
const ID_REFRESH: usize = 2;
const ID_QUIT: usize = 3;
const ID_STARTUP: usize = 4;
const ID_SHOW_PANEL: usize = 5;
const ID_DESKTOP: usize = 6;

struct App {
    hwnd: HANDLE,
    tray_icon: HANDLE,
    tray_added: bool,
    fonts: Fonts,
    rows: Arc<Mutex<Vec<DeviceReading>>>,
    updated: Arc<Mutex<String>>,
    interval: Arc<AtomicU64>,
    settings: settings::Settings,
    /// VID/PID of the mouse that moved most recently, from Raw Input.
    last_used: Mutex<Option<(u16, u16)>>,
    /// Raw Input device handle -> VID/PID, so we do not ask for the name on
    /// every single mouse event.
    dev_cache: Mutex<HashMap<isize, (u16, u16)>>,
    /// Last device drawn on the tray ring, for change logging only.
    last_shown: Option<String>,
    tx: Sender<()>,
}

static mut APP: *mut App = ptr::null_mut();

/// Wall-clock milliseconds of the last scan, used to rate-limit the rescan
/// that mouse activity triggers.
static LAST_SCAN_MS: AtomicU64 = AtomicU64::new(0);

/// Minimum gap between two activity-triggered scans.
const ACTIVITY_RESCAN_MS: u64 = 400;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe fn app<'a>() -> &'a mut App {
    &mut *APP
}

/// Off by default: the tool writes no files in normal use. Set ATK_TRAY_DEBUG=1
/// to trace tray registration when diagnosing a machine.
fn log(msg: &str) {
    use std::io::Write;
    if std::env::var_os("ATK_TRAY_DEBUG").is_none() {
        return;
    }
    let path = std::env::temp_dir().join("atk-tray.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", msg);
    }
}

fn now_hms() -> String {
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
    }
}

fn make_nid(hwnd: HANDLE, icon: HANDLE, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_APP_TRAY;
    nid.hIcon = icon;
    fill_wide(&mut nid.szTip, tip);
    nid
}

impl App {
    fn new(tx: Sender<()>) -> Self {
        Self {
            hwnd: ptr::null_mut(),
            tray_icon: ptr::null_mut(),
            tray_added: false,
            fonts: Fonts::new(),
            rows: Arc::new(Mutex::new(Vec::new())),
            updated: Arc::new(Mutex::new(String::new())),
            interval: Arc::new(AtomicU64::new(60)),
            settings: settings::Settings::default(),
            last_used: Mutex::new(None),
            dev_cache: Mutex::new(HashMap::new()),
            last_shown: None,
            tx,
        }
    }

    /// Reads happen off the UI thread; the result is posted back so painting
    /// never blocks on a HID transaction (which can take 260 ms when asleep).
    fn start_worker(&self, rx: Receiver<()>) {
        let rows = Arc::clone(&self.rows);
        let updated = Arc::clone(&self.updated);
        let interval = Arc::clone(&self.interval);
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || loop {
            let result = scan(&ScanOptions::default());
            let ok = result.iter().any(|r| r.result.is_ok());
            LAST_SCAN_MS.store(now_ms(), Ordering::Relaxed);
            *rows.lock().unwrap() = result;
            *updated.lock().unwrap() = now_hms();
            unsafe {
                PostMessageW(hwnd as HANDLE, WM_APP_DATA, 0, 0);
            }
            // A sleeping mouse answers nothing. Retrying on the normal 60s
            // cadence would leave the tray stale for up to a minute after the
            // user comes back, so poll quickly until the device answers again.
            let secs = if ok {
                interval.load(Ordering::Relaxed)
            } else {
                5
            };
            match rx.recv_timeout(Duration::from_secs(secs.clamp(3, 3600))) {
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        });
    }

    fn add_tray(&mut self) {
        unsafe {
            let i = icon::make_idle_icon();
            if i.is_null() {
                return;
            }
            self.tray_icon = i;
            let nid = make_nid(self.hwnd, i, "ATK 电量 · 读取中");
            let ok = Shell_NotifyIconW(NIM_ADD, &nid);
            log(&format!(
                "add_tray icon={:?} shell={} cbSize={}",
                i, ok, nid.cbSize
            ));
            self.tray_added = true;
        }
    }

    fn refresh_tray(&mut self) {
        let (selected, tip, shown): (Option<(u8, bool)>, String, Option<String>) = {
            let rows = self.rows.lock().unwrap();
            let updated = self.updated.lock().unwrap().clone();
            let last = *self.last_used.lock().unwrap();

            // The tray has room for exactly one ring, so surface the lowest
            // reading: with two mice in rotation, the one about to die is the
            // one worth seeing. The tooltip lists every device.
            let lowest = rows
                .iter()
                .filter_map(|d| d.result.as_ref().ok().map(|v| (d, v)))
                .min_by_key(|(_, v)| v.percent)
                .map(|(d, _)| d);

            // The device the user last moved wins, even if it is asleep: the
            // tray is meant to answer "how is the mouse in my hand doing?".
            // Raw Input IDs are translated first: a receiver can expose its
            // mouse interface under a different VID/PID than the HID
            // collection that carries the battery report. Without this the
            // MCHOSE (input 3837:100A, battery 3554:FA09) never matched.
            let recent = last.and_then(|(v, p)| {
                let (v, p) = battery_id_for_activity(v, p);
                rows.iter().find(|d| d.vid == v && d.pid == p)
            });
            let chosen = recent.or(lowest);
            let shown = chosen.map(|d| d.name.clone());

            let selected = chosen.and_then(|d| {
                d.result
                    .as_ref()
                    .ok()
                    .map(|v| (v.percent, matches!(v.power, Power::Charging | Power::Full)))
            });

            let tip = if rows.is_empty() {
                "ATK 电量 · 未检测到设备".to_string()
            } else {
                let mut t = String::new();
                for d in rows.iter() {
                    match &d.result {
                        Ok(v) => t.push_str(&format!("{} {}%\n", d.name, v.percent)),
                        Err(_) => t.push_str(&format!("{} --\n", d.name)),
                    }
                }
                t.push_str(&updated);
                t
            };
            (selected, tip, shown)
        };
        if shown != self.last_shown {
            log(&format!(
                "tray shows {}",
                shown.as_deref().unwrap_or("idle")
            ));
            self.last_shown = shown;
        }
        unsafe {
            let new_icon = match selected {
                Some((pct, charging)) => icon::make_icon(pct, charging),
                None => icon::make_idle_icon(),
            };
            if new_icon.is_null() {
                return;
            }
            if !self.tray_icon.is_null() {
                DestroyIcon(self.tray_icon);
            }
            self.tray_icon = new_icon;
            let nid = make_nid(self.hwnd, new_icon, &tip);
            let ok = if self.tray_added {
                Shell_NotifyIconW(NIM_MODIFY, &nid)
            } else {
                self.tray_added = true;
                Shell_NotifyIconW(NIM_ADD, &nid)
            };
            log(&format!(
                "refresh_tray icon={:?} shell={} tip={}",
                new_icon, ok, tip
            ));
        }
    }

    fn remove_tray(&mut self) {
        unsafe {
            if self.tray_added {
                let nid = make_nid(self.hwnd, ptr::null_mut(), "");
                Shell_NotifyIconW(NIM_DELETE, &nid);
                self.tray_added = false;
            }
            if !self.tray_icon.is_null() {
                DestroyIcon(self.tray_icon);
                self.tray_icon = ptr::null_mut();
            }
        }
    }

    fn toggle_window(&self) {
        unsafe {
            if IsWindowVisible(self.hwnd) != 0 {
                ShowWindow(self.hwnd, SW_HIDE);
            } else {
                ShowWindow(self.hwnd, SW_SHOW);
                SetForegroundWindow(self.hwnd);
            }
        }
    }

    fn show_menu(&self) {
        unsafe {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, ID_OPEN, wide("打开面板").as_ptr());
            AppendMenuW(menu, MF_STRING, ID_REFRESH, wide("立即刷新").as_ptr());
            // State is read from the filesystem every time the menu opens, so a
            // shortcut the user removed by hand shows up as unchecked.
            let auto = if atk_core::startup::is_enabled() {
                MF_CHECKED
            } else {
                0
            };
            AppendMenuW(
                menu,
                MF_STRING | auto,
                ID_STARTUP,
                wide("开机自启").as_ptr(),
            );
            let show = if self.settings.show_panel {
                MF_CHECKED
            } else {
                0
            };
            AppendMenuW(
                menu,
                MF_STRING | show,
                ID_SHOW_PANEL,
                wide("启动时打开面板").as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(
                menu,
                MF_STRING,
                ID_DESKTOP,
                wide("创建桌面快捷方式").as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(menu, MF_STRING, ID_QUIT, wide("退出").as_ptr());

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            // Required, otherwise the menu stays on screen after the click.
            SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN,
                pt.x,
                pt.y,
                0,
                self.hwnd,
                ptr::null(),
            );
            DestroyMenu(menu);
            if cmd != 0 {
                SendMessageW(self.hwnd, WM_COMMAND, cmd as usize, 0);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HANDLE, msg: u32, wp: usize, lp: isize) -> isize {
    if APP.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let a = &*APP;
            let rows = {
                let g = a.rows.lock().unwrap();
                (*g).clone()
            };
            let updated = {
                let g = a.updated.lock().unwrap();
                (*g).clone()
            };
            paint::paint(hdc, &rows, &a.fonts, &updated, rc.right, rc.bottom);
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_APP_DATA => {
            app().refresh_tray();
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_INPUT => {
            // The wParam of WM_INPUT is not a usable HRAWINPUT here (it came
            // through as 0/1), so read the queue directly instead of decoding
            // a single event handle.
            let hdr_size = std::mem::size_of::<RAWINPUTHEADER>();
            let mut buf = [0u8; 4096];
            let mut size = buf.len() as u32;
            let read = GetRawInputBuffer(
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                &mut size,
                hdr_size as u32,
            );

            let a = app();
            // A WM_INPUT arrival means the user moved something even when the
            // queue comes back empty, which it often does once the event has
            // been delivered. Refreshing only on a non-empty read made the
            // panel look dead while the mouse was moving.
            let saw_activity = true;

            // GetRawInputBuffer returns the *number of events*; the byte count
            // comes back through the size parameter. Using the return value as
            // a byte length made the loop condition never hold, so not a single
            // event was ever parsed.
            let events = if read == u32::MAX { 0 } else { read as usize };
            let total = size as usize;
            let mut offset = 0usize;
            for _ in 0..events {
                if offset + hdr_size > total {
                    break;
                }
                let hdr = unsafe { &*(buf.as_ptr().add(offset) as *const RAWINPUTHEADER) };
                let hdev = hdr.hDevice;
                let dwsize = hdr.dwSize as usize;
                if dwsize < hdr_size || offset + dwsize > total {
                    break;
                }
                if !hdev.is_null() {
                    let key = hdev as isize;
                    let cached = a.dev_cache.lock().unwrap().get(&key).copied();
                    let id = match cached {
                        Some(v) => Some(v),
                        None => {
                            let mut nlen: u32 = 0;
                            GetRawInputDeviceInfoW(
                                hdev,
                                RIDI_DEVICENAME,
                                ptr::null_mut(),
                                &mut nlen,
                            );
                            if nlen == 0 {
                                None
                            } else {
                                let mut nb = vec![0u16; nlen as usize];
                                if GetRawInputDeviceInfoW(
                                    hdev,
                                    RIDI_DEVICENAME,
                                    nb.as_mut_ptr() as *mut std::ffi::c_void,
                                    &mut nlen,
                                ) == u32::MAX
                                {
                                    None
                                } else {
                                    let name = String::from_utf16_lossy(&nb);
                                    // Log every newly-seen device handle, not just
                                    // the first of a batch: with two mice in use we
                                    // need to see which one actually moved.
                                    log(&format!(
                                        "raw input device: {}",
                                        name.trim_end_matches('\0')
                                    ));
                                    match parse_vid_pid(&name) {
                                        Some(v) => {
                                            a.dev_cache.lock().unwrap().insert(key, v);
                                            Some(v)
                                        }
                                        None => None,
                                    }
                                }
                            }
                        }
                    };

                    if let Some(id) = id {
                        let mut last = a.last_used.lock().unwrap();
                        let switched = *last != Some(id);
                        if switched {
                            *last = Some(id);
                            log(&format!("active device {:04X}:{:04X}", id.0, id.1));
                        }
                        drop(last);

                        if switched {
                            // A different mouse moved: rescan at once, the
                            // ring must not keep showing the other device.
                            LAST_SCAN_MS.store(now_ms(), Ordering::Relaxed);
                            let _ = a.tx.send(());
                        }
                    }
                }
                offset += dwsize;
            }

            if saw_activity {
                let now = now_ms();
                let prev = LAST_SCAN_MS.load(Ordering::Relaxed);
                if now.saturating_sub(prev) > ACTIVITY_RESCAN_MS {
                    LAST_SCAN_MS.store(now, Ordering::Relaxed);
                    let _ = a.tx.send(());
                }
            }
            0
        }
        WM_APP_TRAY => {
            let ev = (lp as u32) & 0xFFFF;
            if ev == WM_LBUTTONUP {
                app().toggle_window();
            } else if ev == WM_RBUTTONUP {
                app().show_menu();
            }
            0
        }
        WM_COMMAND => {
            match wp & 0xFFFF {
                ID_OPEN => {
                    ShowWindow(hwnd, SW_SHOW);
                    SetForegroundWindow(hwnd);
                }
                ID_REFRESH => {
                    let _ = app().tx.send(());
                }
                ID_STARTUP => {
                    let on = atk_core::startup::is_enabled();
                    if let Err(e) = atk_core::startup::set_enabled(!on) {
                        let text = wide(&format!("设置开机自启失败：{e}"));
                        let cap = wide("ATK 电量");
                        MessageBoxW(hwnd, text.as_ptr(), cap.as_ptr(), MB_ICONERROR);
                    }
                }
                ID_SHOW_PANEL => {
                    let a = app();
                    a.settings.show_panel = !a.settings.show_panel;
                    settings::save(&a.settings);
                }
                ID_DESKTOP => {
                    if let Some(p) = atk_core::startup::desktop_lnk_path() {
                        if let Err(e) = atk_core::startup::create_shortcut(&p, "", "ATK 鼠标电量")
                        {
                            let text = wide(&format!("创建桌面快捷方式失败：{e}"));
                            let cap = wide("ATK 电量");
                            MessageBoxW(hwnd, text.as_ptr(), cap.as_ptr(), MB_ICONERROR);
                        }
                    }
                }
                ID_QUIT => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            // Closing the panel keeps the tray running.
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    log("=== start ===");
    unsafe {
        // CreateMutexW does not clear the last error on success, so a stale
        // 183 from an earlier call would look like "already running" and make
        // the process exit instantly.
        SetLastError(0);
        let _mutex = CreateMutexW(
            ptr::null(),
            0,
            wide("Local\\atk-battery-single-instance").as_ptr(),
        );
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // A second launch should surface the running instance instead of
            // doing nothing, which otherwise looks like a broken shortcut.
            let existing = FindWindowW(wide(CLASS_NAME).as_ptr(), ptr::null());
            if !existing.is_null() {
                ShowWindow(existing, SW_SHOW);
                SetForegroundWindow(existing);
            }
            return;
        }

        let (tx, rx) = channel::<()>();
        APP = Box::into_raw(Box::new(App::new(tx)));

        let hinst = GetModuleHandleW(ptr::null());
        let cls = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW as *const u16),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: cls.as_ptr(),
        };
        RegisterClassW(&wc);

        let (sw, sh) = (GetSystemMetrics(0), GetSystemMetrics(1));
        let (ww, wh) = (404, 240);
        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            wide(TITLE).as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            (sw - ww) / 2,
            (sh - wh) / 2,
            ww,
            wh,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            return;
        }

        let a = app();
        a.hwnd = hwnd;
        a.settings = settings::load();
        a.add_tray();
        a.start_worker(rx);

        // Watch every mouse, even while our window is not focused, so the
        // tray can follow whichever device the user actually picked up.
        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        let raw_ok = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        log(&format!("raw input registered={}", raw_ok));

        // `--tray` is what the Startup shortcut passes: login always stays in
        // the tray. A manual launch follows the user's preference.
        let from_login = std::env::args().any(|arg| arg == "--tray");
        if !from_login && a.settings.show_panel {
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
        }

        log("window created, entering message loop");
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        app().remove_tray();
    }
}

/// Pull VID/PID out of a Raw Input device path such as
/// `\\?\HID#VID_3554&PID_FA09&MI_00&Col01#...`
fn parse_vid_pid(path: &str) -> Option<(u16, u16)> {
    let lower = path.to_ascii_lowercase();
    let v = lower.find("vid_")? + 4;
    let vid = u16::from_str_radix(lower.get(v..v + 4)?, 16).ok()?;
    let p = lower.find("pid_")? + 4;
    let pid = u16::from_str_radix(lower.get(p..p + 4)?, 16).ok()?;
    Some((vid, pid))
}

/// Raw Input reports the standard mouse interface, which can live on a
/// different VID/PID than the HID collection that answers battery queries.
/// Translate known aliases so the tray ring follows the mouse in hand.
fn battery_id_for_activity(vid: u16, pid: u16) -> (u16, u16) {
    match (vid, pid) {
        // MCHOSE A7 V2 PRO: input 3837:100A, battery receiver 3554:FA09.
        (0x3837, 0x100A) => (0x3554, 0xFA09),
        _ => (vid, pid),
    }
}

#[cfg(test)]
mod tests {
    use super::battery_id_for_activity;

    #[test]
    fn maps_mchose_mouse_to_battery_receiver() {
        assert_eq!(battery_id_for_activity(0x3837, 0x100A), (0x3554, 0xFA09));
    }

    #[test]
    fn keeps_unmapped_ids_unchanged() {
        assert_eq!(battery_id_for_activity(0x373B, 0x1278), (0x373B, 0x1278));
    }
}
