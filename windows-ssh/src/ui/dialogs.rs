//! The server editor and the list of programs outside the tunnel.

use super::form::*;
use hvssh::config::{Profile, parse_link};
use std::{
    cell::{Cell, RefCell},
    mem,
    ptr::null_mut,
    rc::Rc,
};
use windows_sys::Win32::{
    Foundation::HWND,
    System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    },
    UI::{
        Controls::Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OPENFILENAMEW},
        Controls::EM_SETLIMITTEXT,
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::*,
    },
};

const OK: usize = 1;
const CANCEL: usize = 2;
const LINK: usize = 10;
const BY_KEY: usize = 11;
const BY_PASSWORD: usize = 12;
const ADD: usize = 13;
const REMOVE: usize = 14;

pub fn clipboard_text(owner: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(owner) == 0 {
            return None;
        }
        let data = GetClipboardData(CF_UNICODETEXT.into());
        let text = (!data.is_null()).then(|| GlobalLock(data).cast::<u16>()).filter(|p| !p.is_null()).map(|start| {
            let length = (0..).take_while(|&i| *start.add(i) != 0).count();
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(start, length));
            GlobalUnlock(data);
            text
        });
        CloseClipboard();
        text
    }
}

/// Reads an `ssh://` link from the clipboard, or says why it cannot.
pub fn link_from_clipboard(owner: HWND) -> Option<Profile> {
    let text = clipboard_text(owner).unwrap_or_default();
    match parse_link(&text) {
        Ok(profile) => Some(profile),
        Err(error) => {
            let help = "Copy the server's ssh:// link in Hesam Void first, then try again.";
            ask(owner, &format!("{error}\n\n{help}"), MB_ICONWARNING);
            None
        }
    }
}

struct Fields {
    name: HWND,
    host: HWND,
    port: HWND,
    user: HWND,
    by_key: HWND,
    by_password: HWND,
    key: HWND,
    key_note: HWND,
    password: HWND,
    udpgw: HWND,
    forget: HWND,
}

impl Fields {
    fn fill(&self, profile: &Profile) {
        set_text(self.name, &profile.name);
        set_text(self.host, &profile.host);
        set_text(self.port, &if profile.port == 0 { 22 } else { profile.port }.to_string());
        set_text(self.user, &profile.user);
        set_text(self.password, &profile.password);
        set_text(self.udpgw, &if profile.udpgw_port == 0 { String::new() } else { profile.udpgw_port.to_string() });
        // A saved key is never shown, so it cannot end up in a screenshot.
        set_text(self.key, "");
        let note = match profile.uses_key() {
            true => "A private key is saved. Paste another one here only to replace it.",
            false => "Paste the whole key, from -----BEGIN to -----END.",
        };
        set_text(self.key_note, note);
        let by_key = profile.uses_key() || profile.password.is_empty();
        set_checked(self.by_key, by_key);
        set_checked(self.by_password, !by_key);
        unsafe { ShowWindow(self.forget, if profile.host_key.is_some() { SW_SHOW } else { SW_HIDE }) };
        self.choose();
    }

    fn choose(&self) {
        let by_key = is_checked(self.by_key);
        enable(self.key, by_key);
        enable(self.password, !by_key);
    }

    fn read(&self, old: &Profile) -> Result<Profile, String> {
        let number = |hwnd, empty: u16| match text_of(hwnd).trim() {
            "" => Ok(empty),
            text => text.parse().map_err(|_| "The port must be between 1 and 65535.".to_owned()),
        };
        let mut profile = Profile {
            name: text_of(self.name),
            host: text_of(self.host),
            port: number(self.port, 22)?,
            user: text_of(self.user),
            udpgw_port: number(self.udpgw, 0)?,
            ..Default::default()
        };
        if is_checked(self.by_key) {
            let fresh = text_of(self.key);
            profile.private_key = if fresh.trim().is_empty() { old.private_key.clone() } else { fresh };
            if !profile.uses_key() {
                return Err("Paste the private key, or choose Password.".into());
            }
        } else {
            profile.password = text_of(self.password);
        }
        profile.validate()?;
        // Another address is another server, with its own identity.
        let same = profile.host == old.host && profile.port == old.port;
        if same && !is_checked(self.forget) {
            profile.host_key = old.host_key.clone();
        }
        Ok(profile)
    }
}

/// Returns the edited profile, or nothing when cancelled.
pub fn edit_server(owner: HWND, profile: Profile, title: &str) -> Option<Profile> {
    let form = Form::new(title, (440, 404), owner, null_mut());
    let row = |n: i32| 14 + n * 30;
    let label = |text, y| form.label(text, [14, y + 3, 90, 18]);
    label("Name:", row(0));
    let name = form.edit("", ES_AUTOHSCROLL, [110, row(0), 200, 23]);
    form.button("Paste link", LINK, [320, row(0) - 1, 106, 25]);
    label("Address:", row(1));
    let host = form.edit("", ES_AUTOHSCROLL, [110, row(1), 200, 23]);
    form.label("Port:", [322, row(1) + 3, 34, 18]);
    let port = form.edit("", ES_NUMBER, [360, row(1), 66, 23]);
    label("User name:", row(2));
    let user = form.edit("", ES_AUTOHSCROLL, [110, row(2), 200, 23]);
    label("Sign in with:", row(3));
    let by_key = form.radio("Private key", BY_KEY, true, [110, row(3) + 1, 100, 20]);
    let by_password = form.radio("Password", BY_PASSWORD, false, [216, row(3) + 1, 100, 20]);
    label("Private key:", row(4));
    let multiline = ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN | WS_VSCROLL as i32;
    let key = form.edit("", multiline, [110, row(4), 316, 84]);
    unsafe { SendMessageW(key, EM_SETLIMITTEXT, 64 * 1024, 0) };
    let key_note = form.label("", [110, row(4) + 88, 316, 32]);
    label("Password:", 256);
    let password = form.edit("", ES_AUTOHSCROLL | ES_PASSWORD, [110, 256, 316, 23]);
    label("UDP port:", 288);
    let udpgw = form.edit("", ES_NUMBER, [110, 288, 66, 23]);
    form.label("Only if the server runs badvpn-udpgw; else leave empty.", [184, 291, 246, 32]);
    let forget = form.checkbox("Forget the saved server identity (after a reinstall)", 0, [110, 326, 316, 20]);
    form.default_button("Save", OK, [254, 366, 82, 26]);
    form.button("Cancel", CANCEL, [344, 366, 82, 26]);

    let fields =
        Rc::new(Fields { name, host, port, user, by_key, by_password, key, key_note, password, udpgw, forget });
    fields.fill(&profile);
    let (done, result) = (Rc::new(Cell::new(false)), Rc::new(RefCell::new(None)));
    let old = RefCell::new(profile);
    let (closed, output) = (done.clone(), result.clone());
    form.handle(move |form, message, w, _| {
        match (message, w & 0xffff) {
            (WM_CLOSE, _) | (WM_COMMAND, CANCEL) => closed.set(true),
            (WM_COMMAND, BY_KEY | BY_PASSWORD) => fields.choose(),
            (WM_COMMAND, LINK) => {
                if let Some(profile) = link_from_clipboard(form.hwnd) {
                    fields.fill(&profile);
                    *old.borrow_mut() = profile;
                }
            }
            (WM_COMMAND, OK) => {
                let read = fields.read(&old.borrow());
                match read {
                    Ok(profile) => {
                        *output.borrow_mut() = Some(profile);
                        closed.set(true);
                    }
                    Err(error) => drop(ask(form.hwnd, &error, MB_ICONWARNING)),
                }
            }
            _ => return None,
        }
        Some(0)
    });
    form.run_modal(owner, name, &done);
    drop(form);
    result.take()
}

fn choose_program(owner: HWND) -> Option<String> {
    let mut path = [0u16; 2048];
    let filter: Vec<u16> = "Programs (*.exe)\0*.exe\0\0".encode_utf16().collect();
    let title = wide("Choose a program");
    unsafe {
        let mut dialog: OPENFILENAMEW = mem::zeroed();
        dialog.lStructSize = mem::size_of_val(&dialog) as u32;
        dialog.hwndOwner = owner;
        dialog.lpstrFilter = filter.as_ptr();
        dialog.lpstrFile = path.as_mut_ptr();
        dialog.nMaxFile = path.len() as u32;
        dialog.lpstrTitle = title.as_ptr();
        dialog.Flags = OFN_FILEMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
        (GetOpenFileNameW(&mut dialog) != 0).then(|| {
            let length = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            String::from_utf16_lossy(&path[..length])
        })
    }
}

pub fn edit_programs(owner: HWND, programs: Vec<String>) -> Option<Vec<String>> {
    let form = Form::new("Programs outside the tunnel", (440, 300), owner, null_mut());
    form.label(
        "These programs use your normal internet connection, for example games that need a low ping. \
         Websites see your real address from them. For a game, choose the game itself, not its launcher.",
        [14, 12, 412, 50],
    );
    let style = WS_TABSTOP | WS_VSCROLL | WS_HSCROLL | LBS_NOINTEGRALHEIGHT as u32;
    let list = form.add("LISTBOX", "", style, 0, [14, 68, 412, 150]);
    form.button("Add...", ADD, [14, 226, 82, 26]);
    form.button("Remove", REMOVE, [104, 226, 82, 26]);
    form.default_button("OK", OK, [254, 262, 82, 26]);
    form.button("Cancel", CANCEL, [344, 262, 82, 26]);
    let add = move |path: &str| unsafe {
        SendMessageW(list, LB_ADDSTRING, 0, wide(path).as_ptr() as isize);
    };
    unsafe { SendMessageW(list, LB_SETHORIZONTALEXTENT, 1200, 0) };
    programs.iter().for_each(|path| add(path));

    let (done, result) = (Rc::new(Cell::new(false)), Rc::new(RefCell::new(None)));
    let (closed, output) = (done.clone(), result.clone());
    let items = RefCell::new(programs);
    form.handle(move |form, message, w, _| {
        match (message, w & 0xffff) {
            (WM_CLOSE, _) | (WM_COMMAND, CANCEL) => closed.set(true),
            (WM_COMMAND, ADD) => {
                if let Some(path) = choose_program(form.hwnd) {
                    let mut items = items.borrow_mut();
                    if !items.iter().any(|known| known.eq_ignore_ascii_case(&path)) {
                        add(&path);
                        items.push(path);
                    }
                }
                unsafe { SetFocus(list) };
            }
            (WM_COMMAND, REMOVE) => unsafe {
                let at = SendMessageW(list, LB_GETCURSEL, 0, 0);
                if at >= 0 {
                    SendMessageW(list, LB_DELETESTRING, at as usize, 0);
                    items.borrow_mut().remove(at as usize);
                }
            },
            (WM_COMMAND, OK) => {
                *output.borrow_mut() = Some(items.take());
                closed.set(true);
            }
            _ => return None,
        }
        Some(0)
    });
    form.run_modal(owner, list, &done);
    drop(form);
    result.take()
}
