//! Profiles and settings on disk, encrypted for this Windows user.

use crate::config::Store;
use std::{io, path::PathBuf, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        BCRYPT_SHA256_ALG_HANDLE, BCryptHash, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        CryptUnprotectData,
    },
};

pub fn sha256(data: &[u8]) -> Result<String, String> {
    let mut hash = [0u8; 32];
    let code = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            null_mut(),
            0,
            data.as_ptr(),
            data.len() as u32,
            hash.as_mut_ptr(),
            hash.len() as u32,
        )
    };
    if code != 0 {
        return Err("Windows could not check a file.".into());
    }
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn crypt(data: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let (none, flags) = (null_mut(), CRYPTPROTECT_UI_FORBIDDEN);
        let done = if protect {
            CryptProtectData(&input, null_mut(), none, null_mut(), null_mut(), flags, &mut output)
        } else {
            CryptUnprotectData(&input, null_mut(), none, null_mut(), null_mut(), flags, &mut output)
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

pub fn folder() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("Windows did not name the settings folder.")?;
    Ok(PathBuf::from(base).join("Hesam Void SSH"))
}

/// An absent file is an empty store; an unreadable one is an error, so that
/// it is never silently replaced.
pub fn load() -> Result<Store, String> {
    let data = match std::fs::read(folder()?.join("servers.dat")) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(e) => return Err(format!("The saved servers cannot be read: {e}")),
    };
    let text = crypt(&data, false).map_err(|_| "The saved servers belong to another Windows user or are damaged.")?;
    serde_json::from_slice(&text).map_err(|_| "The saved servers are damaged.".into())
}

pub fn save(store: &Store) -> Result<(), String> {
    let error = |e: io::Error| format!("The servers cannot be saved: {e}");
    let folder = folder()?;
    std::fs::create_dir_all(&folder).map_err(error)?;
    let text = serde_json::to_vec(store).map_err(|e| e.to_string())?;
    let data = crypt(&text, true).map_err(error)?;
    // Write aside and swap, so a crash never leaves half a file.
    let fresh = folder.join("servers.new");
    std::fs::write(&fresh, data).map_err(error)?;
    std::fs::rename(&fresh, folder.join("servers.dat")).map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_data_is_unreadable_and_comes_back() {
        let secret = b"-----BEGIN OPENSSH PRIVATE KEY-----";
        let stored = crypt(secret, true).unwrap();
        assert!(!stored.windows(10).any(|part| part == &secret[..10]));
        assert_eq!(crypt(&stored, false).unwrap(), secret);
        assert!(crypt(b"garbage", false).is_err());
    }

    #[test]
    fn sha256_matches_the_standard() {
        assert_eq!(sha256(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
