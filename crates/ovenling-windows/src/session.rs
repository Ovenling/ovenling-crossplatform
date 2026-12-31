use std::io;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

/// Isolate per-user sockets between simultaneous interactive logins.
pub fn session_id() -> io::Result<u32> {
    let mut session = 0;
    // SAFETY: the output is a live DWORD and the input is our own process.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(session)
}

/// Start a sibling resident with an explicit program path and no inherited
/// handles. In particular, the resident cannot keep shell or browser pipes
/// open after the launcher returns. The returned handle owns the process.
#[cfg(feature = "launcher")]
pub fn start_background(path: &std::path::Path) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let filename = path
        .file_name()
        .filter(|_| path.is_absolute())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut program: Vec<_> = path.as_os_str().encode_wide().collect();
    if program.contains(&0) || program.contains(&(b'"' as u16)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    program.push(0);
    let mut command: Vec<_> = "\""
        .encode_utf16()
        .chain(filename.encode_wide())
        .chain("\" --background".encode_utf16())
        .chain(Some(0))
        .collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: both strings are NUL terminated, the command line is writable
    // and each successfully returned handle acquires exactly one owner.
    unsafe {
        if CreateProcessW(
            program.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_identity_is_stable() {
        assert_eq!(super::session_id().unwrap(), super::session_id().unwrap());
    }
    #[cfg(feature = "launcher")]
    #[test]
    fn background_program_must_have_an_absolute_unambiguous_name() {
        use std::{io::ErrorKind, path::Path};
        for name in [
            "app.exe",
            r"C:\",
            "C:\\path\\file\0extra",
            r#"C:\bad"name.exe"#,
        ] {
            assert_eq!(
                super::start_background(Path::new(name)).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }
}
