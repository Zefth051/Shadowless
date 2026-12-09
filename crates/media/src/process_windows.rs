//! Launch with both a job and a restricted stdio handle list in STARTUPINFOEX.
//! Assigning a job after spawning would leave a window where Core could die first.

use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, PipeReader};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

pub(super) type ToolOutput = PipeReader;

pub(super) struct RunningChild {
    job: Option<OwnedHandle>,
    process: OwnedHandle,
}

impl RunningChild {
    pub(super) fn spawn(command: Command) -> io::Result<(Self, ToolOutput, PipeReader)> {
        let path = executable(Path::new(command.get_program()))?;
        let application = wide(path.as_os_str())?;
        let mut command_line = Vec::new();
        quote_arg(path.as_os_str(), &mut command_line)?;
        for arg in command.get_args() {
            command_line.push(b' ' as u16);
            quote_arg(arg, &mut command_line)?;
        }
        command_line.push(0);

        // All media callers inherit Core's environment, with FFREPORT suppressed.
        let mut entries: Vec<_> = env::vars_os()
            .filter(|(key, _)| !key.eq_ignore_ascii_case("FFREPORT"))
            .collect();
        entries.sort_by_cached_key(|(key, _)| key.to_string_lossy().to_uppercase());
        let mut environment = Vec::new();
        for (key, value) in entries {
            environment.extend(key.encode_wide());
            environment.push(b'=' as u16);
            environment.extend(wide(&value)?);
        }
        if environment.is_empty() {
            environment.push(0);
        }
        environment.push(0);

        // SAFETY: null attributes create an unnamed, non-inheritable job.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        check(!job.is_null())?;
        // SAFETY: CreateJobObjectW returned a new owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let job_handle = job.as_raw_handle();
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle and limit structure remain live during the call.
        check(
            unsafe {
                SetInformationJobObject(
                    job_handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            } != 0,
        )?;

        let (stdout, stdout_writer) = io::pipe()?;
        let (stderr, stderr_writer) = io::pipe()?;
        let stdin = inheritable(&File::open("NUL")?)?;
        let stdout_writer = inheritable(&stdout_writer)?;
        let stderr_writer = inheritable(&stderr_writer)?;
        let stdio = [
            stdin.as_raw_handle(),
            stdout_writer.as_raw_handle(),
            stderr_writer.as_raw_handle(),
        ];

        let attributes = ProcessAttributes::new()?;
        // SAFETY: both slices and the referenced handles outlive process creation.
        unsafe {
            attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &stdio)?;
            attributes.set(
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                std::slice::from_ref(&job_handle),
            )?;
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = stdio;
        startup.lpAttributeList = attributes.raw;
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the buffers are terminated, command_line is writable and all handles
        // and attribute storage remain live. Windows assigns the job before execution.
        check(
            unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                    environment.as_ptr().cast(),
                    null(),
                    &startup.StartupInfo,
                    &mut info,
                )
            } != 0,
        )?;
        // SAFETY: success transfers both handles to the caller.
        let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
        drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
        Ok((
            Self {
                job: Some(job),
                process,
            },
            stdout,
            stderr,
        ))
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: the process handle is live for both calls.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                check(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } != 0)?;
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        drop(self.job.take());
        // SAFETY: closing the job terminates its members and the process handle
        // remains valid for the wait. Bounded: termination can wait on pending I/O and a cancelled export
        // must not hang Core's shutdown; the job already guarantees the process dies.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 10_000) };
    }
}

struct ProcessAttributes {
    raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}

impl ProcessAttributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: a null list queries the required size for two attributes.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        check(bytes != 0)?;
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let raw = storage.as_mut_ptr().cast();
        // SAFETY: storage is aligned and large enough for the attribute list.
        check(unsafe { InitializeProcThreadAttributeList(raw, 2, 0, &mut bytes) } != 0)?;
        Ok(Self {
            raw,
            _storage: storage,
        })
    }

    /// The slice must remain live for the lifetime of the list.
    unsafe fn set(&self, attribute: u32, handles: &[HANDLE]) -> io::Result<()> {
        check(
            unsafe {
                UpdateProcThreadAttribute(
                    self.raw,
                    0,
                    attribute as usize,
                    handles.as_ptr().cast(),
                    std::mem::size_of_val(handles),
                    null_mut(),
                    null(),
                )
            } != 0,
        )
    }
}

impl Drop for ProcessAttributes {
    fn drop(&mut self) {
        // SAFETY: the initialized list still points into its backing storage.
        unsafe { DeleteProcThreadAttributeList(self.raw) };
    }
}

fn inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    let mut duplicate = null_mut();
    // SAFETY: the source handle is live and duplicate receives a new handle.
    check(
        unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                handle.as_raw_handle(),
                current,
                &mut duplicate,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        } != 0,
    )?;
    // SAFETY: successful duplication returned an owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

fn executable(path: &Path) -> io::Result<PathBuf> {
    let path = if path.extension().is_none() {
        path.with_extension("exe")
    } else {
        path.to_owned()
    };
    if path.is_absolute() || path.components().count() > 1 {
        return std::path::absolute(path);
    }
    let current_exe = env::current_exe()?;
    let search_path = env::var_os("PATH").unwrap_or_default();
    current_exe
        .parent()
        .into_iter()
        .map(Path::to_owned)
        .chain(env::split_paths(&search_path))
        .map(|dir| dir.join(&path))
        .find(|candidate| candidate.is_file())
        .map(std::path::absolute)
        .transpose()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Media executable was not found"))
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in media process argument",
        ));
    }
    wide.push(0);
    Ok(wide)
}

// Quote for the Microsoft C runtime, doubling backslashes before quotes.
fn quote_arg(arg: &OsStr, command_line: &mut Vec<u16>) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    command_line.push(QUOTE);
    let mut slashes = 0;
    for unit in arg.encode_wide() {
        match unit {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in media process argument",
                ))
            }
            SLASH => slashes += 1,
            _ => {
                let count = if unit == QUOTE {
                    2 * slashes + 1
                } else {
                    slashes
                };
                command_line.extend(std::iter::repeat_n(SLASH, count));
                command_line.push(unit);
                slashes = 0;
            }
        }
    }
    command_line.extend(std::iter::repeat_n(SLASH, 2 * slashes));
    command_line.push(QUOTE);
    Ok(())
}

fn check(success: bool) -> io::Result<()> {
    if success {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
