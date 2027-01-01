//! The Wintun virtual network adapter (wintun.net), through its DLL.

use super::wide;
use std::{
    ffi::c_void,
    io,
    path::Path,
    ptr::{null, null_mut},
    sync::{Arc, RwLock},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    },
    core::GUID,
};

/// The official, signed wintun 0.14.1 for 64-bit Windows.
const SHA256: &str = "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce";
/// Fixed, so Windows recognizes the adapter as the same network every time.
const ADAPTER_ID: GUID = GUID::from_u128(0x8d5d3c5e_7f0a_4c1b_9b5e_2f4a6c8e1d37);
const RING: u32 = 16 * 1024 * 1024;

type Handle = *mut c_void;

pub struct Wintun {
    create: unsafe extern "system" fn(*const u16, *const u16, *const GUID) -> Handle,
    close: unsafe extern "system" fn(Handle),
    luid: unsafe extern "system" fn(Handle, *mut u64),
    start: unsafe extern "system" fn(Handle, u32) -> Handle,
    end: unsafe extern "system" fn(Handle),
    wait_event: unsafe extern "system" fn(Handle) -> HANDLE,
    receive: unsafe extern "system" fn(Handle, *mut u32) -> *mut u8,
    release: unsafe extern "system" fn(Handle, *const u8),
    allocate: unsafe extern "system" fn(Handle, u32) -> *mut u8,
    send: unsafe extern "system" fn(Handle, *const u8),
}

impl Wintun {
    pub fn load(path: &Path) -> Result<Self, String> {
        const MISSING: &str = "The file wintun.dll is missing. Unpack the whole ZIP file and start the app from there.";
        let file = std::fs::read(path).map_err(|_| MISSING)?;
        // This process runs as administrator: load exactly this file or none.
        if super::storage::sha256(&file)? != SHA256 {
            return Err("The file wintun.dll is damaged or has been replaced. Unpack the ZIP file again.".into());
        }
        let name = wide(&path.to_string_lossy());
        // The signatures are those of wintun.h for version 0.14.
        #[allow(clippy::missing_transmute_annotations)]
        unsafe {
            let library = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if library.is_null() {
                return Err(format!("wintun.dll cannot be loaded: {}", io::Error::last_os_error()));
            }
            macro_rules! function {
                ($name:literal) => {
                    std::mem::transmute(GetProcAddress(library, $name.as_ptr().cast()).ok_or(MISSING)?)
                };
            }
            Ok(Self {
                create: function!(c"WintunCreateAdapter"),
                close: function!(c"WintunCloseAdapter"),
                luid: function!(c"WintunGetAdapterLUID"),
                start: function!(c"WintunStartSession"),
                end: function!(c"WintunEndSession"),
                wait_event: function!(c"WintunGetReadWaitEvent"),
                receive: function!(c"WintunReceivePacket"),
                release: function!(c"WintunReleaseReceivePacket"),
                allocate: function!(c"WintunAllocateSendPacket"),
                send: function!(c"WintunSendPacket"),
            })
        }
    }
}

pub struct Adapter {
    wintun: Arc<Wintun>,
    adapter: Handle,
    /// Null once closed. Readers and writers hold the lock while they use it.
    session: RwLock<usize>,
    closing: HANDLE,
    luid: u64,
}

// The Wintun session functions are thread-safe; closing takes the lock.
unsafe impl Send for Adapter {}
unsafe impl Sync for Adapter {}

impl Adapter {
    pub fn create(wintun: Arc<Wintun>) -> Result<Self, String> {
        let error = |what: &str| format!("{what}: {}", io::Error::last_os_error());
        let (name, kind) = (wide("Hesam Void SSH"), wide("Hesam Void SSH"));
        unsafe {
            let adapter = (wintun.create)(name.as_ptr(), kind.as_ptr(), &ADAPTER_ID);
            if adapter.is_null() {
                return Err(error("The virtual network adapter cannot be created"));
            }
            let mut luid = 0;
            (wintun.luid)(adapter, &mut luid);
            let session = (wintun.start)(adapter, RING);
            if session.is_null() {
                let message = error("The virtual network adapter cannot be started");
                (wintun.close)(adapter);
                return Err(message);
            }
            let closing = CreateEventW(null(), 1, 0, null());
            Ok(Self { wintun, adapter, session: RwLock::new(session as usize), closing, luid })
        }
    }

    pub fn luid(&self) -> u64 {
        self.luid
    }

    /// Hands every packet to `deliver` until it returns false or the adapter
    /// closes.
    pub fn read_packets(&self, mut deliver: impl FnMut(Vec<u8>) -> bool) {
        loop {
            // The lock is released before delivering, which can take long.
            let (packet, error, event) = {
                let session = self.session.read().unwrap();
                if *session == 0 {
                    return;
                }
                let session = *session as Handle;
                unsafe {
                    let mut size = 0;
                    let data = (self.wintun.receive)(session, &mut size);
                    if data.is_null() {
                        (None, GetLastError(), (self.wintun.wait_event)(session))
                    } else {
                        let packet = std::slice::from_raw_parts(data, size as usize).to_vec();
                        (self.wintun.release)(session, data);
                        (Some(packet), 0, null_mut())
                    }
                }
            };
            match packet {
                Some(packet) => {
                    if !deliver(packet) {
                        return;
                    }
                }
                None if error == ERROR_NO_MORE_ITEMS => {
                    let events = [self.closing, event];
                    let woken = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, INFINITE) };
                    if woken != WAIT_OBJECT_0 + 1 {
                        return;
                    }
                }
                None => return,
            }
        }
    }

    /// Drops the packet when the adapter is closed or its buffer is full.
    pub fn write_packet(&self, packet: &[u8]) {
        let session = self.session.read().unwrap();
        if *session == 0 || packet.is_empty() {
            return;
        }
        let session = *session as Handle;
        unsafe {
            let data = (self.wintun.allocate)(session, packet.len() as u32);
            if !data.is_null() {
                data.copy_from_nonoverlapping(packet.as_ptr(), packet.len());
                (self.wintun.send)(session, data);
            }
        }
    }

    /// Removes the adapter from Windows.
    pub fn close(&self) {
        unsafe { SetEvent(self.closing) };
        let mut session = self.session.write().unwrap();
        if *session != 0 {
            unsafe {
                (self.wintun.end)(*session as Handle);
                (self.wintun.close)(self.adapter);
            }
            *session = 0;
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.close();
        unsafe { CloseHandle(self.closing) };
    }
}
