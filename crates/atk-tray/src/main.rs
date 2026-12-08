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
const IDC_ARROW: usize = 32512;

const ID_OPEN: usize = 1;
const ID_REFRESH: usize = 2;
const ID_QUIT: usize = 3;
const ID_STARTUP: usize = 4;
const ID_SHOW_PANEL: usize = 5;
const ID_DESKTOP: usize = 6;

/// What a tray icon currently shows, so an unchanged reading does not rebuild
/// the HICON or call Shell_NotifyIcon again.
struct TrayState {
    icon: HANDLE,
    view: DeviceView,
}

/// The drawable state of one device's tray icon. Equality is the "did anything
/// visible change" test used to skip redundant GDI work.
#[derive(PartialEq, Eq, Clone)]
struct DeviceView {
    pct: u8,
    charging: bool,
    asleep: bool,
}

struct App {
    hwnd: HANDLE,
    /// One tray icon per battery device. Key = stable uID from VID/PID.
    tray: HashMap<u32, TrayState>,
    fonts: Fonts,
    rows: Arc<Mutex<Vec<DeviceReading>>>,
    updated: Arc<Mutex<String>>,
    interval: Arc<AtomicU64>,
    settings: settings::Settings,
    tx: Sender<()>,
}

static mut APP: *mut App = ptr::null_mut();

/// Wall-clock milliseconds of the last scan, used to rate-limit the rescan
/// that mouse activity triggers.
static LAST_SCAN_MS: AtomicU64 = AtomicU64::new(0);

/// Timestamp of the last wake-probe scan (see WM_INPUT). Kept separate so a
/// long-sleeping device does not turn every movement into a 100 ms rescan.
static LAST_WAKE_MS: AtomicU64 = AtomicU64::new(0);

/// Minimum gap between two activity-triggered scans. Mouse movement fires
/// hundreds of WM_INPUT per second, so a full HID scan on each is wasteful.
const ACTIVITY_RESCAN_MS: u64 = 400;

/// A sleeping device that just got movement deserves one immediate probe —
/// like the vendor web driver reacting to inputreport. Throttled so a device
/// stuck asleep (or a stray input source) cannot spin at 100 ms forever.
const WAKE_PROBE_THROTTLE_MS: u64 = 2000;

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

/// Stable tray slot id for a device. Windows identifies tray icons by
/// (hwnd, uID), so packing VID/PID keeps a slot stable across rescans and
/// gives every device its own icon.
fn tray_uid(vid: u16, pid: u16) -> u32 {
    ((vid as u32) << 16) | pid as u32
}

fn make_nid(hwnd: HANDLE, uid: u32, icon: HANDLE, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = uid;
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
            tray: HashMap::new(),
            fonts: Fonts::new(),
            rows: Arc::new(Mutex::new(Vec::new())),
            updated: Arc::new(Mutex::new(String::new())),
            interval: Arc::new(AtomicU64::new(60)),
            settings: settings::Settings::default(),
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

    /// One tray icon per device: each ring shows that device's own reading.
    /// No "follow the last used mouse" logic — with N devices there are just
    /// N icons, so switching mice never has to race a single shared slot.
    fn refresh_tray(&mut self) {
        let rows = self.rows.lock().unwrap().clone();

        // Build the desired view for every device, carrying both what to draw
        // and what to show in the tooltip.
        let mut want: HashMap<u32, (DeviceView, String)> = HashMap::new();
        if rows.is_empty() {
            want.insert(
                tray_uid(0, 0),
                (
                    DeviceView {
                        pct: 0,
                        charging: false,
                        asleep: true,
                    },
                    "ATK 电量 · 未检测到设备".to_string(),
                ),
            );
        } else {
            for d in rows.iter() {
                let view = match &d.result {
                    Ok(v) => DeviceView {
                        pct: v.percent,
                        charging: matches!(v.power, Power::Charging | Power::Full),
                        asleep: false,
                    },
                    Err(_) => DeviceView {
                        pct: 0,
                        charging: false,
                        asleep: true,
                    },
                };
                let tip = match &d.result {
                    Ok(v) => format!("{} {}%", d.name, v.percent),
                    Err(_) => format!("{} 无响应（休眠中）", d.name),
                };
                want.insert(tray_uid(d.vid, d.pid), (view, tip));
            }
        }

        unsafe {
            // Drop icons whose device disappeared (unplugged / no longer seen).
            let gone: Vec<u32> = self
                .tray
                .keys()
                .filter(|uid| !want.contains_key(uid))
                .copied()
                .collect();
            for uid in gone {
                let nid = make_nid(self.hwnd, uid, ptr::null_mut(), "");
                Shell_NotifyIconW(NIM_DELETE, &nid);
                if let Some(old) = self.tray.remove(&uid) {
                    DestroyIcon(old.icon);
                }
                log(&format!("tray delete uid={:08X}", uid));
            }

            for (uid, (view, tip)) in want {
                // Skip when nothing the icon shows has changed. This keeps a
                // continuously-moving mouse from churning HICONs and GDI heap.
                if let Some(cur) = self.tray.get(&uid) {
                    if cur.view == view {
                        continue;
                    }
                }
                let is_new = !self.tray.contains_key(&uid);
                let icon = if view.asleep {
                    icon::make_idle_icon()
                } else {
                    icon::make_icon(view.pct, view.charging)
                };
                if icon.is_null() {
                    continue;
                }
                let nid = make_nid(self.hwnd, uid, icon, &tip);
                let ok = if is_new {
                    Shell_NotifyIconW(NIM_ADD, &nid)
                } else {
                    Shell_NotifyIconW(NIM_MODIFY, &nid)
                };
                log(&format!(
                    "tray {} uid={:08X} shell={} tip={}",
                    if is_new { "add" } else { "mod" },
                    uid,
                    ok,
                    tip
                ));
                if let Some(old) = self.tray.insert(uid, TrayState { icon, view }) {
                    DestroyIcon(old.icon);
                }
            }
        }
    }

    fn remove_tray(&mut self) {
        unsafe {
            for uid in self.tray.keys() {
                let nid = make_nid(self.hwnd, *uid, ptr::null_mut(), "");
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            for (uid, state) in self.tray.drain() {
                if !state.icon.is_null() {
                    DestroyIcon(state.icon);
                }
                log(&format!("tray remove uid={:08X}", uid));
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
            // A WM_INPUT arrival is our "the user is moving something" signal.
            // We no longer need to decode which device moved: every device has
            // its own tray icon, so there is no single slot to switch. Just
            // drain the queue so messages keep flowing, then decide how soon
            // to rescan.
            let hdr_size = std::mem::size_of::<RAWINPUTHEADER>();
            let mut buf = [0u8; 4096];
            let mut size = buf.len() as u32;
            let read = GetRawInputBuffer(
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                &mut size,
                hdr_size as u32,
            );
            // Drain is best-effort; GetRawInputBuffer often returns 0 once the
            // event has been delivered to the message, which is fine.

            let a = app();
            let now = now_ms();
            // One immediate probe when a sleeping device shows activity, the
            // way the vendor web driver queries off its inputreport event.
            // Throttled so a device that stays asleep (or a stray input source)
            // cannot spin a full HID scan every 100 ms.
            let any_asleep = a.rows.lock().unwrap().iter().any(|d| d.result.is_err());
            let wake_probe = any_asleep
                && now.saturating_sub(LAST_WAKE_MS.load(Ordering::Relaxed))
                    > WAKE_PROBE_THROTTLE_MS;
            let within_gap =
                now.saturating_sub(LAST_SCAN_MS.load(Ordering::Relaxed)) <= ACTIVITY_RESCAN_MS;
            if wake_probe || !within_gap {
                LAST_SCAN_MS.store(now, Ordering::Relaxed);
                if wake_probe {
                    LAST_WAKE_MS.store(now, Ordering::Relaxed);
                }
                let _ = a.tx.send(());
            }
            let _ = read;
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
        // Tray icons are created by refresh_tray() on the first scan result,
        // one per discovered device.
        a.start_worker(rx);

        // Watch mouse activity even while unfocused: it is the wake signal
        // that tells us a sleeping device may now answer a battery query.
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

#[cfg(test)]
mod tests {
    use super::tray_uid;

    #[test]
    fn tray_slot_is_stable_and_unique_per_device() {
        assert_eq!(tray_uid(0x373B, 0x1278), 0x373B_1278);
        assert_eq!(tray_uid(0x3554, 0xFA09), 0x3554_FA09);
        assert_ne!(tray_uid(0x373B, 0x1278), tray_uid(0x3554, 0xFA09));
    }
}
