use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_READ_DATA, FILE_WRITE_DATA,
    OPEN_EXISTING, READ_CONTROL, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

pub(crate) const OVERLAY_SUFFIX: &str = "-overlay";

#[derive(Debug)]
pub(crate) struct Stream {
    pipe: OwnedHandle,
    cancel: Option<Arc<OwnedHandle>>,
}

impl Stream {
    pub(crate) fn connect(path: &Path) -> io::Result<Self> {
        let name = pipe_name(path)?;
        // SAFETY: name is NUL-terminated. Identification limits the server to
        // inspecting the client identity, without allowing impersonation.
        let pipe = unsafe {
            owned(CreateFileW(
                name.as_ptr(),
                FILE_READ_DATA | FILE_WRITE_DATA | READ_CONTROL | SYNCHRONIZE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            ))
        }
        .map_err(|err| {
            if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                io::Error::new(ErrorKind::WouldBlock, err)
            } else {
                err
            }
        })?;
        verify_private(&pipe)?;
        Ok(Self { pipe, cancel: None })
    }

    pub(crate) fn cancellation(&mut self) -> io::Result<Cancellation> {
        let event = Arc::new(create_event()?);
        self.cancel = Some(event.clone());
        Ok(Cancellation(event))
    }

    fn operation(
        &self,
        timeout: u32,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL,
    ) -> io::Result<usize> {
        let closing = || io::Error::new(ErrorKind::ConnectionAborted, "Core pipe is closing");
        if let Some(cancel) = &self.cancel {
            // SAFETY: the cancellation event stays live while borrowed.
            if unsafe { WaitForSingleObject(cancel.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                return Err(closing());
            }
        }
        let ready = create_event()?;
        let mut operation = OVERLAPPED {
            hEvent: ready.as_raw_handle(),
            ..Default::default()
        };
        let operation = &raw mut operation;
        let handle = self.pipe.as_raw_handle();
        let mut count = 0;
        // SAFETY: the handle, events, operation and I/O buffer stay live until
        // GetOverlappedResult confirms completion, including after cancellation.
        unsafe {
            let status = if start(handle, operation) != 0 {
                WAIT_OBJECT_0
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(err);
                }
                if let Some(cancel) = &self.cancel {
                    let events = [ready.as_raw_handle(), cancel.as_raw_handle()];
                    WaitForMultipleObjects(2, events.as_ptr(), 0, timeout)
                } else {
                    WaitForSingleObject(ready.as_raw_handle(), timeout)
                }
            };
            if status == WAIT_OBJECT_0 {
                return if GetOverlappedResult(handle, operation, &mut count, 0) != 0 {
                    Ok(count as usize)
                } else {
                    Err(io::Error::last_os_error())
                };
            }
            let err = match status {
                WAIT_TIMEOUT => io::Error::new(ErrorKind::TimedOut, "Core pipe I/O timed out"),
                WAIT_FAILED => io::Error::last_os_error(),
                _ => closing(),
            };
            CancelIoEx(handle, operation);
            GetOverlappedResult(handle, operation, &mut count, 1);
            Err(err)
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let result = self.operation(INFINITE, |handle, op| {
            // SAFETY: operation keeps the overlapped state and buffer live until completion.
            unsafe { ReadFile(handle, buf.as_mut_ptr(), len, null_mut(), op) }
        });
        match result {
            Err(err)
                if matches!(
                    err.raw_os_error().map(|code| code as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
                ) =>
            {
                Ok(0)
            }
            other => other,
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        self.operation(1_000, |handle, op| {
            // SAFETY: operation keeps the overlapped state and buffer live until completion.
            unsafe { WriteFile(handle, buf.as_ptr(), len, null_mut(), op) }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Cancellation(Arc<OwnedHandle>);

impl Cancellation {
    pub(crate) fn cancel(&self) {
        // SAFETY: self holds the event handle live.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

fn create_event() -> io::Result<OwnedHandle> {
    // SAFETY: creates an unnamed manual-reset event with a non-inheritable handle.
    unsafe { owned(CreateEventW(null(), 1, 0, null())) }
}

unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller transfers a newly opened handle, checked above.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn pipe_name(path: &Path) -> io::Result<Vec<u16>> {
    const PREFIX: &str = r"\\.\pipe\";
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.len() <= PREFIX.len()
        || name.len() > 256
        || !name
            .iter()
            .zip(PREFIX.bytes())
            .all(|(&unit, expected)| unit <= 127 && (unit as u8).eq_ignore_ascii_case(&expected))
        || name[PREFIX.len()..]
            .iter()
            .any(|&unit| [0, u16::from(b'/'), u16::from(b'\\')].contains(&unit))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Expected a local Windows named-pipe path",
        ));
    }
    name.push(0);
    Ok(name)
}

fn verify_private(pipe: &OwnedHandle) -> io::Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        EqualSid, GetAce, GetSecurityDescriptorControl, ACCESS_ALLOWED_ACE,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

    struct Descriptor(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);
    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
            unsafe { LocalFree(self.0) };
        }
    }

    let user = current_user()?;
    let (mut owner, mut dacl, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: outputs are valid and owner/DACL borrow the returned descriptor.
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = Descriptor(descriptor);
    let (mut control, mut revision) = (0, 0);
    let mut ace = null_mut();
    // SAFETY: user storage holds a TOKEN_USER and the descriptor owns the returned ACL and SID.
    let private = unsafe {
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        !owner.is_null()
            && EqualSid(owner, sid) != 0
            && !dacl.is_null()
            && (*dacl).AceCount == 1
            && GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && GetAce(dacl, 0, &mut ace) != 0
            && {
                let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                u32::from((*ace).Header.AceType) == ACCESS_ALLOWED_ACE_TYPE
                    && (*ace).Header.AceFlags == 0
                    && matches!((*ace).Mask, GENERIC_ALL | FILE_ALL_ACCESS)
                    && EqualSid((&raw mut (*ace).SidStart).cast(), sid) != 0
            }
    };
    if private {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Core requires a private pipe ACL owned by the current user",
        ))
    }
}

fn current_user() -> io::Result<Vec<usize>> {
    use std::mem::size_of;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY};

    let mut token = null_mut();
    // SAFETY: token receives a newly owned handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { owned(token)? };
    let mut bytes = 0;
    // SAFETY: a zero-length query reports the required size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes) };
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(err);
    }
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: storage is aligned for TOKEN_USER and holds at least bytes bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}
