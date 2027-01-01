//! Small helpers for plain Win32 windows.

use std::{
    cell::{Cell, RefCell},
    mem,
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{COLOR_3DFACE, CreateFontIndirectW, DeleteObject, HFONT, UpdateWindow},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, SystemParametersInfoForDpi},
        Input::KeyboardAndMouse::{EnableWindow, SetFocus},
        WindowsAndMessaging::*,
    },
};

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

type Handler = Box<dyn Fn(&Form, u32, WPARAM, LPARAM) -> Option<LRESULT>>;

pub struct Form {
    pub hwnd: HWND,
    layout: RefCell<Vec<(HWND, [i32; 4], bool)>>,
    fonts: Cell<[HFONT; 2]>,
    handler: RefCell<Option<Rc<Handler>>>,
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let form = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Form;
        if let Some(form) = form.as_ref() {
            if message == WM_DPICHANGED {
                let area = &*(l as *const RECT);
                let (width, height) = (area.right - area.left, area.bottom - area.top);
                SetWindowPos(hwnd, null_mut(), area.left, area.top, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
                form.arrange();
                return 0;
            }
            let handler = form.handler.borrow().clone();
            if let Some(result) = handler.and_then(|handle| handle(form, message, w, l)) {
                return result;
            }
        }
        DefWindowProcW(hwnd, message, w, l)
    }
}

pub fn register_class() {
    unsafe {
        let name = wide("HesamVoidSSH");
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hIcon: LoadIconW(instance, 1 as _),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_3DFACE + 1) as _,
            lpszClassName: name.as_ptr(),
            ..mem::zeroed()
        };
        RegisterClassW(&class);
    }
}

impl Form {
    /// Sizes are in 96-dpi pixels of the client area.
    pub fn new(title: &str, size: (i32, i32), owner: HWND, menu: HMENU) -> Rc<Self> {
        unsafe {
            let minimize = if owner.is_null() { WS_MINIMIZEBOX } else { 0 };
            let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | minimize;
            let extended = if owner.is_null() { 0 } else { WS_EX_DLGMODALFRAME };
            let dpi = if owner.is_null() { GetDpiForSystem() } else { GetDpiForWindow(owner) };
            let scale = |value: i32| value * dpi as i32 / 96;
            let mut area = RECT { left: 0, top: 0, right: scale(size.0), bottom: scale(size.1) };
            AdjustWindowRectExForDpi(&mut area, style, i32::from(!menu.is_null()), extended, dpi);
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            let mut around = RECT::default();
            if owner.is_null() || GetWindowRect(owner, &mut around) == 0 {
                SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut around).cast(), 0);
            }
            let x = (around.left + around.right - width) / 2;
            let y = ((around.top + around.bottom - height) / 2).max(0);
            let hwnd = CreateWindowExW(
                extended,
                wide("HesamVoidSSH").as_ptr(),
                wide(title).as_ptr(),
                style,
                x,
                y,
                width,
                height,
                owner,
                menu,
                GetModuleHandleW(null()),
                null(),
            );
            let form = Rc::new(Self {
                hwnd,
                layout: RefCell::default(),
                fonts: Cell::new([null_mut(); 2]),
                handler: RefCell::new(None),
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::as_ptr(&form) as isize);
            form
        }
    }

    pub fn handle(&self, handler: impl Fn(&Form, u32, WPARAM, LPARAM) -> Option<LRESULT> + 'static) {
        *self.handler.borrow_mut() = Some(Rc::new(Box::new(handler)));
    }

    pub fn add(&self, class: &str, text: &str, style: u32, id: usize, area: [i32; 4]) -> HWND {
        let edge = if class == "EDIT" || class == "LISTBOX" { WS_EX_CLIENTEDGE } else { 0 };
        unsafe {
            let hwnd = CreateWindowExW(
                edge,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                self.hwnd,
                id as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            self.layout.borrow_mut().push((hwnd, area, false));
            hwnd
        }
    }

    pub fn label(&self, text: &str, area: [i32; 4]) -> HWND {
        self.add("STATIC", text, 0, 0, area)
    }
    pub fn edit(&self, text: &str, style: i32, area: [i32; 4]) -> HWND {
        self.add("EDIT", text, WS_TABSTOP | style as u32, 0, area)
    }
    pub fn button(&self, text: &str, id: usize, area: [i32; 4]) -> HWND {
        self.add("BUTTON", text, WS_TABSTOP, id, area)
    }
    pub fn default_button(&self, text: &str, id: usize, area: [i32; 4]) -> HWND {
        self.add("BUTTON", text, WS_TABSTOP | BS_DEFPUSHBUTTON as u32, id, area)
    }
    pub fn checkbox(&self, text: &str, id: usize, area: [i32; 4]) -> HWND {
        self.add("BUTTON", text, WS_TABSTOP | BS_AUTOCHECKBOX as u32, id, area)
    }
    pub fn radio(&self, text: &str, id: usize, first: bool, area: [i32; 4]) -> HWND {
        let group = if first { WS_GROUP | WS_TABSTOP } else { 0 };
        self.add("BUTTON", text, group | BS_AUTORADIOBUTTON as u32, id, area)
    }
    pub fn group(&self, text: &str, area: [i32; 4]) -> HWND {
        self.add("BUTTON", text, BS_GROUPBOX as u32, 0, area)
    }

    pub fn make_bold(&self, control: HWND) {
        for item in self.layout.borrow_mut().iter_mut().filter(|item| item.0 == control) {
            item.2 = true;
        }
    }

    /// Places every control for the current DPI, in the Windows UI font.
    pub fn arrange(&self) {
        unsafe {
            let dpi = GetDpiForWindow(self.hwnd).max(96);
            let scale = |value: i32| value * dpi as i32 / 96;
            let mut metrics: NONCLIENTMETRICSW = mem::zeroed();
            metrics.cbSize = mem::size_of_val(&metrics) as u32;
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, metrics.cbSize, (&raw mut metrics).cast(), 0, dpi);
            let normal = CreateFontIndirectW(&metrics.lfMessageFont);
            metrics.lfMessageFont.lfWeight = 700;
            metrics.lfMessageFont.lfHeight = metrics.lfMessageFont.lfHeight * 5 / 4;
            let bold = CreateFontIndirectW(&metrics.lfMessageFont);
            for &(hwnd, [x, y, w, h], is_bold) in self.layout.borrow().iter() {
                MoveWindow(hwnd, scale(x), scale(y), scale(w), scale(h), 1);
                SendMessageW(hwnd, WM_SETFONT, if is_bold { bold } else { normal } as WPARAM, 1);
            }
            for font in self.fonts.replace([normal, bold]) {
                DeleteObject(font);
            }
        }
    }

    pub fn show(&self) {
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
            UpdateWindow(self.hwnd);
        }
    }

    /// Runs as a dialog until `done` is set.
    pub fn run_modal(&self, owner: HWND, first: HWND, done: &Cell<bool>) {
        unsafe {
            self.arrange();
            EnableWindow(owner, 0);
            self.show();
            SetFocus(first);
            let mut message = mem::zeroed();
            while !done.get() {
                if GetMessageW(&mut message, null_mut(), 0, 0) <= 0 {
                    PostQuitMessage(0);
                    break;
                }
                if IsDialogMessageW(self.hwnd, &message) == 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
        }
    }
}

impl Drop for Form {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
            for font in self.fonts.get() {
                DeleteObject(font);
            }
        }
    }
}

pub fn text_of(hwnd: HWND) -> String {
    unsafe {
        let mut buffer = vec![0u16; GetWindowTextLengthW(hwnd) as usize + 1];
        let length = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
        String::from_utf16_lossy(&buffer[..length as usize])
    }
}

/// Only touches the control when the text differs, so it never flickers.
pub fn set_text(hwnd: HWND, text: &str) {
    if text_of(hwnd) != text {
        unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
    }
}

pub fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) == 1 }
}

pub fn set_checked(hwnd: HWND, on: bool) {
    unsafe { SendMessageW(hwnd, BM_SETCHECK, usize::from(on), 0) };
}

pub fn enable(hwnd: HWND, on: bool) {
    unsafe { EnableWindow(hwnd, i32::from(on)) };
}

pub fn ask(owner: HWND, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(owner, wide(text).as_ptr(), wide("Hesam Void SSH").as_ptr(), style) }
}
