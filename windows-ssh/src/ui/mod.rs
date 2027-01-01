//! The main window and the tray icon.

mod dialogs;
mod form;

use form::*;
use hvssh::{
    config::Store,
    platform::Platform,
    session::{Phase, Session, Status, Ui},
    windows::{Windows, autostart, storage},
};
use std::{
    cell::{Cell, RefCell},
    io::Write,
    mem,
    ptr::{null, null_mut},
    rc::Rc,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{COLOR_3DFACE, GetSysColor, GetSysColorBrush, SetBkColor, SetTextColor},
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{
        Controls::{ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

const CHANGED: u32 = WM_APP + 1;
const TRUST: u32 = WM_APP + 2;
const TRUSTED: u32 = WM_APP + 3;
const TRAY: u32 = WM_APP + 4;
const SHOW: u32 = WM_APP + 5;

const ADD: usize = 101;
const EDIT: usize = 102;
const DELETE: usize = 103;
const PASTE: usize = 104;
const SERVERS: usize = 105;
const CONNECT: usize = 110;
const DISCONNECT: usize = 111;
const KILL_SWITCH: usize = 120;
const IRAN: usize = 121;
const PROGRAMS: usize = 122;
const AUTOSTART: usize = 123;
const CONNECT_ON_START: usize = 124;
const OPEN: usize = 130;
const EXIT: usize = 131;
const LOG: usize = 132;
const ABOUT: usize = 133;
/// Shows "&" as it is, instead of as an underline.
const SS_NOPREFIX: u32 = 0x80;

/// Brings messages from the connection's threads to the window.
struct Messages(usize);

impl Messages {
    fn post<T>(&self, message: u32, value: T) {
        let value = Box::into_raw(Box::new(value));
        unsafe {
            if PostMessageW(self.0 as HWND, message, 0, value as LPARAM) == 0 {
                drop(Box::from_raw(value));
            }
        }
    }
}

type Question = (String, oneshot::Sender<bool>);

impl Ui for Messages {
    fn changed(&self) {
        unsafe { PostMessageW(self.0 as HWND, CHANGED, 0, 0) };
    }
    fn trust(&self, fingerprint: String) -> oneshot::Receiver<bool> {
        let (answer, receiver) = oneshot::channel();
        self.post::<Question>(TRUST, (fingerprint, answer));
        receiver
    }
    fn trusted(&self, host_key: String) {
        self.post(TRUSTED, host_key);
    }
}

fn log_path() -> Option<std::path::PathBuf> {
    storage::folder().ok().map(|folder| folder.join("log.txt"))
}

/// A short history of the connection, without addresses, names or keys.
fn log(line: &str) {
    let Some(path) = log_path() else { return };
    if std::fs::metadata(&path).is_ok_and(|file| file.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let _ = path.parent().map(std::fs::create_dir_all);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (h, m, s) = (time / 3600 % 24, time / 60 % 60, time % 60);
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{h:02}:{m:02}:{s:02} UTC  {}", line.replace('\n', " "));
    }
}

fn clock(seconds: u64) -> String {
    format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

fn size(bytes: f64) -> String {
    match bytes {
        b if b < 1e3 => format!("{b:.0} B"),
        b if b < 1e6 => format!("{:.0} KB", b / 1e3),
        b if b < 1e9 => format!("{:.1} MB", b / 1e6),
        b => format!("{:.2} GB", b / 1e9),
    }
}

struct Controls {
    servers: HWND,
    edit: HWND,
    delete: HWND,
    state: HWND,
    detail: HWND,
    speed: HWND,
    total: HWND,
    kill_switch: HWND,
    connect: HWND,
    disconnect: HWND,
    menu: HMENU,
}

struct App {
    hwnd: HWND,
    controls: Controls,
    store: RefCell<Store>,
    session: RefCell<Option<Session>>,
    platform: RefCell<Option<Arc<dyn Platform>>>,
    last_phase: Cell<Phase>,
    last_problem: RefCell<Option<String>>,
    /// Time and totals of the previous speed reading.
    sample: Cell<(Instant, u64, u64)>,
    taskbar_created: u32,
    told_about_tray: Cell<bool>,
    exiting: Cell<bool>,
}

impl App {
    fn status(&self) -> Option<Status> {
        self.session.borrow().as_ref().map(Session::status)
    }

    fn is_active(&self) -> bool {
        self.status().is_some_and(|status| status.phase != Phase::Disconnected)
    }

    fn save(&self) {
        if let Err(error) = storage::save(&self.store.borrow()) {
            ask(self.hwnd, &error, MB_ICONERROR);
        }
    }

    fn fill_servers(&self) {
        let store = self.store.borrow();
        unsafe {
            SendMessageW(self.controls.servers, CB_RESETCONTENT, 0, 0);
            for profile in &store.profiles {
                SendMessageW(self.controls.servers, CB_ADDSTRING, 0, wide(&profile.name).as_ptr() as isize);
            }
            SendMessageW(self.controls.servers, CB_SETCURSEL, store.selected, 0);
        }
    }

    fn connect(&self, patient: bool) {
        if self.is_active() {
            return;
        }
        let (profile, settings) = {
            let store = self.store.borrow();
            let Some(profile) = store.profiles.get(store.selected) else {
                return;
            };
            (profile.clone(), store.settings.clone())
        };
        if self.platform.borrow().is_none() {
            match Windows::new() {
                Ok(platform) => *self.platform.borrow_mut() = Some(Arc::new(platform)),
                Err(error) => {
                    ask(self.hwnd, &error, MB_ICONERROR);
                    return;
                }
            }
        }
        let platform = self.platform.borrow().clone().unwrap();
        log("connecting");
        self.sample.set((Instant::now(), 0, 0));
        let messages = Arc::new(Messages(self.hwnd as usize));
        *self.session.borrow_mut() = Some(Session::start(platform, profile, settings, patient, messages));
        self.refresh();
    }

    fn disconnect(&self) {
        if let Some(session) = &*self.session.borrow() {
            session.stop();
        }
        enable(self.controls.disconnect, false);
    }

    /// Settings take effect with the next connection.
    fn after_setting(&self) {
        self.save();
        self.refresh();
        if self.is_active() {
            let text = "The change takes effect the next time you connect. Reconnect now?";
            if ask(self.hwnd, text, MB_YESNO | MB_ICONQUESTION) == IDYES {
                let session = self.session.borrow_mut().take();
                drop(session); // Waits until everything is closed.
                self.connect(false);
            }
        }
    }

    fn refresh(&self) {
        let c = &self.controls;
        let status = self.status();
        let phase = status.as_ref().map_or(Phase::Disconnected, |s| s.phase);
        let active = phase != Phase::Disconnected;
        let problem = status.as_ref().and_then(|s| s.problem.clone());
        let time = status.as_ref().map_or(0, |s| s.since.elapsed().as_secs());
        set_text(
            c.state,
            &match phase {
                Phase::Connected => format!("Connected    {}", clock(time)),
                Phase::Connecting => "Connecting...".into(),
                Phase::Reconnecting => "Reconnecting...".into(),
                Phase::Disconnected if problem.is_some() => "Not connected".into(),
                Phase::Disconnected => "Disconnected".into(),
            },
        );
        let blocked = status.as_ref().is_some_and(|s| s.blocked);
        let detail = match (&problem, phase) {
            (problem, Phase::Reconnecting) if blocked => {
                let why = problem.clone().unwrap_or_default();
                format!("The internet is blocked until the connection is back. {why}")
            }
            (Some(problem), _) => problem.clone(),
            (None, Phase::Connected) => {
                let udp = status.as_ref().is_some_and(|s| s.udp);
                let udp = if udp { " Calls and games can use UDP." } else { "" };
                format!("All traffic goes through your server.{udp}")
            }
            (None, Phase::Disconnected) => "Your traffic uses the normal internet connection.".into(),
            _ => String::new(),
        };
        set_text(c.detail, &detail);

        let (up, down) = self.session.borrow().as_ref().map_or((0, 0), Session::totals);
        let (then, old_up, old_down) = self.sample.get();
        let seconds = then.elapsed().as_secs_f64();
        if seconds > 0.8 {
            let rate = |now: u64, old: u64| size(now.saturating_sub(old) as f64 / seconds);
            let speed = format!("Down: {}/s      Up: {}/s", rate(down, old_down), rate(up, old_up));
            set_text(c.speed, if phase == Phase::Connected { &speed } else { "Down: -      Up: -" });
            self.sample.set((Instant::now(), up, down));
        }
        set_text(c.total, &format!("Total: {} received, {} sent", size(down as f64), size(up as f64)));

        let store = self.store.borrow();
        let any = !store.profiles.is_empty();
        set_checked(c.kill_switch, store.settings.kill_switch);
        enable(c.connect, any && !active);
        enable(c.disconnect, active);
        for control in [c.servers, c.edit, c.delete] {
            enable(control, any && !active);
        }
        unsafe {
            let check = |id: usize, on| {
                let state = if on { MF_CHECKED } else { MF_UNCHECKED };
                CheckMenuItem(c.menu, id as u32, state);
            };
            check(KILL_SWITCH, store.settings.kill_switch);
            check(IRAN, store.settings.iran_direct);
            check(CONNECT_ON_START, store.settings.connect_on_start);
            for id in [EDIT, DELETE] {
                let state = if any && !active { MF_ENABLED } else { MF_GRAYED };
                EnableMenuItem(c.menu, id as u32, state);
            }
        }

        if phase != self.last_phase.get() || problem != *self.last_problem.borrow() {
            log(&format!("{phase:?} {}", problem.as_deref().unwrap_or_default()));
            self.tray(NIM_MODIFY, None);
            let hidden = unsafe { IsWindowVisible(self.hwnd) } == 0;
            let was = self.last_phase.replace(phase);
            *self.last_problem.borrow_mut() = problem.clone();
            if hidden && phase != was {
                match phase {
                    Phase::Connected => self.tray(NIM_MODIFY, Some("Connected.")),
                    Phase::Reconnecting if blocked => {
                        self.tray(NIM_MODIFY, Some("Connection lost. The internet is blocked until it is back."));
                    }
                    Phase::Reconnecting => self.tray(NIM_MODIFY, Some("Connection lost. Reconnecting...")),
                    Phase::Disconnected => {
                        let text = problem.unwrap_or_else(|| "Disconnected.".into());
                        self.tray(NIM_MODIFY, Some(&text));
                    }
                    Phase::Connecting => {}
                }
            }
        }
    }

    fn tray(&self, action: NOTIFY_ICON_MESSAGE, balloon: Option<&str>) {
        let phase = self.status().map_or(Phase::Disconnected, |s| s.phase);
        unsafe {
            let mut data: NOTIFYICONDATAW = mem::zeroed();
            data.cbSize = mem::size_of_val(&data) as u32;
            data.hWnd = self.hwnd;
            data.uID = 1;
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = TRAY;
            let icon = if phase == Phase::Connected { 1 } else { 2 };
            let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
            let icon = LoadImageW(GetModuleHandleW(null()), icon as _, IMAGE_ICON, w, h, LR_SHARED);
            data.hIcon = icon;
            let copy = |target: &mut [u16], text: &str| {
                let text: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
                target[..text.len()].copy_from_slice(&text);
            };
            copy(&mut data.szTip, &format!("Hesam Void SSH - {phase:?}"));
            if let Some(text) = balloon {
                data.uFlags |= NIF_INFO;
                copy(&mut data.szInfoTitle, "Hesam Void SSH");
                copy(&mut data.szInfo, text);
            }
            Shell_NotifyIconW(action, &data);
        }
    }

    fn show(&self) {
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
        }
    }

    fn tray_menu(&self) {
        unsafe {
            let menu = CreatePopupMenu();
            let active = self.is_active();
            let add = |id: usize, text: &str, on: bool| {
                let state = if on { MF_ENABLED } else { MF_GRAYED };
                AppendMenuW(menu, MF_STRING | state, id, wide(text).as_ptr());
            };
            add(OPEN, "Open", true);
            add(CONNECT, "Connect", !active && !self.store.borrow().profiles.is_empty());
            add(DISCONNECT, "Disconnect", active);
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            add(EXIT, "Exit", true);
            SetMenuDefaultItem(menu, OPEN as u32, 0);
            let mut at = mem::zeroed();
            GetCursorPos(&mut at);
            // Needed for the menu to close when clicking elsewhere.
            SetForegroundWindow(self.hwnd);
            TrackPopupMenu(menu, TPM_RIGHTBUTTON, at.x, at.y, 0, self.hwnd, null());
            DestroyMenu(menu);
        }
    }

    fn close(&self) {
        if self.is_active() {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            if !self.told_about_tray.replace(true) {
                self.tray(NIM_MODIFY, Some("Still connected. Use this icon to open the app or to exit."));
            }
        } else {
            self.exit();
        }
    }

    fn exit(&self) {
        if self.exiting.replace(true) {
            return;
        }
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        let session = self.session.borrow_mut().take();
        drop(session); // Waits until the network is back to normal.
        self.tray(NIM_DELETE, None);
        log("exit");
        unsafe { PostQuitMessage(0) };
    }

    fn add_server(&self, profile: hvssh::config::Profile) {
        if let Some(profile) = dialogs::edit_server(self.hwnd, profile, "Add server") {
            {
                let mut store = self.store.borrow_mut();
                store.profiles.push(profile);
                if !self.is_active() {
                    store.selected = store.profiles.len() - 1;
                }
            }
            self.save();
            self.fill_servers();
        }
    }

    fn command(&self, id: usize, code: u32) {
        match id {
            SERVERS if code == CBN_SELCHANGE => {
                let at = unsafe { SendMessageW(self.controls.servers, CB_GETCURSEL, 0, 0) };
                self.store.borrow_mut().selected = at.max(0) as usize;
                self.save();
            }
            ADD => self.add_server(Default::default()),
            PASTE => {
                if let Some(profile) = dialogs::link_from_clipboard(self.hwnd) {
                    self.add_server(profile);
                }
            }
            EDIT => {
                let (at, profile) = {
                    let store = self.store.borrow();
                    (store.selected, store.profiles.get(store.selected).cloned())
                };
                let edited = profile.and_then(|p| dialogs::edit_server(self.hwnd, p, "Edit server"));
                if let Some(profile) = edited {
                    self.store.borrow_mut().profiles[at] = profile;
                    self.save();
                    self.fill_servers();
                }
            }
            DELETE => {
                let (at, name) = {
                    let store = self.store.borrow();
                    (store.selected, store.profiles.get(store.selected).map(|p| p.name.clone()))
                };
                let Some(name) = name else { return };
                let text = format!("Delete \"{name}\" from this app? The server itself is not changed.");
                if ask(self.hwnd, &text, MB_YESNO | MB_ICONQUESTION) == IDYES {
                    let mut store = self.store.borrow_mut();
                    store.profiles.remove(at);
                    store.selected = at.min(store.profiles.len().saturating_sub(1));
                    drop(store);
                    self.save();
                    self.fill_servers();
                }
            }
            CONNECT => return self.connect(false),
            DISCONNECT => return self.disconnect(),
            KILL_SWITCH => {
                {
                    let settings = &mut self.store.borrow_mut().settings;
                    settings.kill_switch = !settings.kill_switch;
                }
                return self.after_setting();
            }
            IRAN => {
                {
                    let settings = &mut self.store.borrow_mut().settings;
                    settings.iran_direct = !settings.iran_direct;
                }
                return self.after_setting();
            }
            PROGRAMS => {
                let programs = self.store.borrow().settings.direct_apps.clone();
                if let Some(chosen) = dialogs::edit_programs(self.hwnd, programs.clone())
                    && chosen != programs
                {
                    self.store.borrow_mut().settings.direct_apps = chosen;
                    return self.after_setting();
                }
            }
            CONNECT_ON_START => {
                {
                    let settings = &mut self.store.borrow_mut().settings;
                    settings.connect_on_start = !settings.connect_on_start;
                }
                self.save();
            }
            AUTOSTART => {
                let on = autostart::is_on();
                let result = if on { autostart::turn_off() } else { autostart::turn_on() };
                if let Err(error) = result {
                    ask(self.hwnd, &error, MB_ICONERROR);
                }
                self.show_autostart();
            }
            OPEN => self.show(),
            EXIT => return self.exit(),
            LOG => {
                if let Some(path) = log_path() {
                    let path = wide(&path.to_string_lossy());
                    unsafe {
                        let notepad = wide("notepad.exe");
                        ShellExecuteW(self.hwnd, null(), notepad.as_ptr(), path.as_ptr(), null(), SW_SHOWNORMAL);
                    }
                }
            }
            ABOUT => {
                let text = format!(
                    "Hesam Void SSH {}\n\nSends all traffic of this computer through your own SSH server.\n\n\
                     Uses Wintun, (c) WireGuard LLC.",
                    env!("CARGO_PKG_VERSION")
                );
                ask(self.hwnd, &text, MB_ICONINFORMATION);
            }
            _ => return,
        }
        self.refresh();
    }

    fn show_autostart(&self) {
        let state = if autostart::is_on() { MF_CHECKED } else { MF_UNCHECKED };
        unsafe { CheckMenuItem(self.controls.menu, AUTOSTART as u32, state) };
    }

    fn message(&self, message: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        match message {
            WM_COMMAND => self.command(w & 0xffff, (w >> 16) as u32),
            WM_CLOSE => self.close(),
            WM_TIMER | CHANGED => self.refresh(),
            SHOW => self.show(),
            TRAY => match l as u32 & 0xffff {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => self.show(),
                WM_RBUTTONUP => self.tray_menu(),
                _ => {}
            },
            TRUST => {
                let (fingerprint, answer) = *unsafe { Box::from_raw(l as *mut Question) };
                self.show();
                let text = format!(
                    "You are connecting to this server for the first time. Its fingerprint is:\n\n{fingerprint}\n\n\
                     Trust it? The app remembers it and refuses to connect if it ever changes.\n\n\
                     To compare, run this on the server:\nssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub"
                );
                let _ = answer.send(ask(self.hwnd, &text, MB_YESNO | MB_ICONQUESTION) == IDYES);
            }
            TRUSTED => {
                let key = *unsafe { Box::from_raw(l as *mut String) };
                {
                    let mut store = self.store.borrow_mut();
                    let selected = store.selected;
                    if let Some(profile) = store.profiles.get_mut(selected) {
                        profile.host_key = Some(key);
                    }
                }
                self.save();
            }
            WM_POWERBROADCAST => {
                if w as u32 == PBT_APMRESUMEAUTOMATIC
                    && let Some(session) = &*self.session.borrow()
                {
                    session.wake();
                }
                return Some(1);
            }
            WM_ENDSESSION if w != 0 => self.exit(),
            WM_CTLCOLORSTATIC if l as HWND == self.controls.state => unsafe {
                let color = match self.last_phase.get() {
                    Phase::Connected => 0x0000_7a1e,
                    Phase::Connecting | Phase::Reconnecting => 0x0000_6fc0,
                    Phase::Disconnected => 0x0050_5050,
                };
                SetTextColor(w as _, color);
                SetBkColor(w as _, GetSysColor(COLOR_3DFACE));
                return Some(GetSysColorBrush(COLOR_3DFACE) as LRESULT);
            },
            // Explorer restarted and lost the icon.
            other if other == self.taskbar_created => self.tray(NIM_ADD, None),
            _ => return None,
        }
        Some(0)
    }
}

fn menu() -> HMENU {
    unsafe {
        let bar = CreateMenu();
        let submenu = |title: &str, items: &[(usize, &str)]| {
            let menu = CreatePopupMenu();
            for &(id, text) in items {
                if id == 0 {
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                } else {
                    AppendMenuW(menu, MF_STRING, id, wide(text).as_ptr());
                }
            }
            AppendMenuW(bar, MF_POPUP, menu as usize, wide(title).as_ptr());
        };
        submenu(
            "&File",
            &[
                (AUTOSTART, "Start with &Windows"),
                (CONNECT_ON_START, "&Connect when the app starts"),
                (0, ""),
                (EXIT, "E&xit"),
            ],
        );
        submenu(
            "&Server",
            &[(ADD, "&Add..."), (PASTE, "Add from copied &link"), (0, ""), (EDIT, "&Edit..."), (DELETE, "&Delete")],
        );
        submenu(
            "&Options",
            &[
                (KILL_SWITCH, "&Block internet if SSH drops"),
                (IRAN, "&Iranian sites outside the tunnel"),
                (PROGRAMS, "&Programs outside the tunnel..."),
            ],
        );
        submenu("&Help", &[(LOG, "Open &log"), (ABOUT, "&About")]);
        bar
    }
}

pub fn run() {
    let hidden = std::env::args().any(|arg| arg == "--tray");
    unsafe {
        // One copy at a time; a second start shows the first one.
        CreateMutexW(null(), 0, wide("Local\\HesamVoidSSH").as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let other = FindWindowW(wide("HesamVoidSSH").as_ptr(), wide("Hesam Void SSH").as_ptr());
            if !hidden && !other.is_null() {
                let mut process = 0;
                GetWindowThreadProcessId(other, &mut process);
                AllowSetForegroundWindow(process);
                PostMessageW(other, SHOW, 0, 0);
            }
            return;
        }
        let classes =
            INITCOMMONCONTROLSEX { dwSize: mem::size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_STANDARD_CLASSES };
        InitCommonControlsEx(&classes);
    }
    register_class();
    let store = match storage::load() {
        Ok(store) => store,
        Err(error) => {
            let text = format!("{error}\n\nStart with an empty list? The old file is kept as servers.old.");
            if ask(null_mut(), &text, MB_YESNO | MB_ICONWARNING) != IDYES {
                return;
            }
            if let Ok(folder) = storage::folder() {
                let _ = std::fs::rename(folder.join("servers.dat"), folder.join("servers.old"));
            }
            Store::default()
        }
    };

    let menu = menu();
    let form = Form::new("Hesam Void SSH", (420, 318), null_mut(), menu);
    form.label("Server:", [14, 17, 50, 18]);
    let servers =
        form.add("COMBOBOX", "", WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32, SERVERS, [68, 13, 338, 260]);
    form.button("Add...", ADD, [68, 44, 80, 25]);
    let edit = form.button("Edit...", EDIT, [154, 44, 80, 25]);
    let delete = form.button("Delete", DELETE, [240, 44, 80, 25]);
    form.group("Status", [14, 78, 392, 160]);
    let state = form.label("", [28, 98, 364, 24]);
    form.make_bold(state);
    let detail = form.add("STATIC", "", SS_NOPREFIX, 0, [28, 126, 364, 64]);
    let speed = form.label("Down: -      Up: -", [28, 194, 364, 18]);
    let total = form.label("", [28, 214, 364, 18]);
    let kill_switch = form.checkbox("Block internet if SSH drops", KILL_SWITCH, [16, 248, 380, 20]);
    let connect = form.default_button("Connect", CONNECT, [204, 280, 98, 27]);
    let disconnect = form.button("Disconnect", DISCONNECT, [308, 280, 98, 27]);
    form.arrange();

    let app = Rc::new(App {
        hwnd: form.hwnd,
        controls: Controls {
            servers,
            edit,
            delete,
            state,
            detail,
            speed,
            total,
            kill_switch,
            connect,
            disconnect,
            menu,
        },
        store: RefCell::new(store),
        session: RefCell::new(None),
        platform: RefCell::new(None),
        last_phase: Cell::new(Phase::Disconnected),
        last_problem: RefCell::new(None),
        sample: Cell::new((Instant::now(), 0, 0)),
        taskbar_created: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        told_about_tray: Cell::new(false),
        exiting: Cell::new(false),
    });
    let handler = app.clone();
    form.handle(move |_, message, w, l| handler.message(message, w, l));
    app.fill_servers();
    app.refresh();
    app.show_autostart();
    app.tray(NIM_ADD, None);
    if let Err(error) = autostart::refresh() {
        log(&error);
    }
    if !hidden {
        form.show();
    }
    if app.store.borrow().settings.connect_on_start {
        app.connect(true);
    }
    unsafe {
        SetTimer(form.hwnd, 1, 1000, None);
        let mut message = mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(form.hwnd, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}
