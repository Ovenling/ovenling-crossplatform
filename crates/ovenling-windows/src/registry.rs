//! Native messaging stores a manifest path in the default value of an HKCU key.
use std::{
    ffi::OsString,
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::{
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyValueW,
        RegDeleteKeyW, RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegSetKeyValueW,
    },
};

fn wide(value: impl AsRef<std::ffi::OsStr>) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.as_ref().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    units.push(0);
    Ok(units)
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code.cast_signed()))
    }
}

/// Read a native messaging registration for the current user.
///
/// # Errors
/// Reports unreadable keys and unexpected value types instead of treating them as absent.
pub fn manifest_path(key: &str) -> io::Result<Option<PathBuf>> {
    let key = wide(key)?;
    let mut data = vec![0_u16; 32_768];
    let mut bytes = u32::try_from(size_of_val(data.as_slice()))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: The key is terminated and data has room for the stated byte count.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            null(),
            RRF_RT_REG_SZ,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    check(status)?;
    let units = &data[..bytes as usize / size_of::<u16>()];
    Ok(Some(
        OsString::from_wide(units.strip_suffix(&[0]).unwrap_or(units)).into(),
    ))
}

/// Register a native manifest, preserving any existing registration at a different path.
///
/// # Errors
/// Reports a conflicting registration, invalid path, or registry error.
pub fn register(key: &str, path: &Path) -> io::Result<()> {
    if let Some(existing) = manifest_path(key)? {
        return if existing == path {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        };
    }
    let key = wide(key)?;
    let value = wide(path)?;
    let bytes = u32::try_from(size_of_val(value.as_slice()))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: Both strings are terminated. The size includes the terminator in bytes.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            null(),
            REG_SZ,
            value.as_ptr().cast(),
            bytes,
        )
    })
}

/// Remove only the matching default value and prune its key if empty.
///
/// # Errors
/// Reports errors accessing or removing the registration.
pub fn unregister(key: &str, path: &Path) -> io::Result<()> {
    if manifest_path(key)?.as_deref() != Some(path) {
        return Ok(());
    }
    let key = wide(key)?;
    // SAFETY: key is terminated and null selects the default value.
    check(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), null()) })?;
    let mut handle = null_mut();
    let mut subkeys = 0;
    let mut values = 0;
    // SAFETY: The successful open gives us a valid handle. Only the two requested
    // counters are written and the handle is closed even if the query fails.
    unsafe {
        check(RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut handle,
        ))?;
        let status = RegQueryInfoKeyW(
            handle,
            null_mut(),
            null_mut(),
            null(),
            &mut subkeys,
            null_mut(),
            null_mut(),
            &mut values,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        RegCloseKey(handle);
        check(status)?;
        if subkeys == 0 && values == 0 {
            check(RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_manifest_ownership_roundtrips() {
        // A unique test key, independent of browser and app registrations.
        let key = format!(
            r"Software\OvenlingNativeTest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let ours = Path::new(r"C:\Мои файлы\browser host.json");
        let other = Path::new(r"C:\other.json");
        assert_eq!(manifest_path(&key).unwrap(), None);
        register(&key, ours).unwrap();
        register(&key, ours).unwrap();
        assert_eq!(
            register(&key, other).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        unregister(&key, other).unwrap();
        assert_eq!(manifest_path(&key).unwrap().as_deref(), Some(ours));
        unregister(&key, ours).unwrap();
        assert_eq!(manifest_path(&key).unwrap(), None);
        unregister(&key, ours).unwrap();
    }
}
