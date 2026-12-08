mod audio;

use super::protocol::{hello_engine, read_event, VERSION};
use super::{HostProcess, ProcessSpawner, DEFAULT_STABLE_PERIOD};
use crate::ipc::windows::{connect_to_child, millis_until, pipe_name, PipeStream, PIPE_PREFIX};
use crate::win_security::{current_user_sid, owned, wide};
use contracts::RecoveryPolicy;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::{self, BufReader, ErrorKind, Write};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{self, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
    CREATE_NO_WINDOW, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTUPINFOEXW,
};

const CONNECT_RETRY: Duration = Duration::from_millis(20);
const KILL_WAIT_MS: u32 = 1000;

#[derive(Debug, Clone)]
pub struct EngineHostConfig {
    /// Path to the EngineHost executable or the dotnet launcher.
    pub executable: PathBuf,
    assembly: Option<PathBuf>,
    /// Bare local pipe name. Defaults to shadowless-engine-<user SID>.
    pub pipe_name: Option<String>,
    /// Relaunch budget and backoff until the host reaches the stable period.
    pub recovery: RecoveryPolicy,
    /// Continuous Ready time required to reset the retry count and delay.
    pub stable_period: Duration,
    /// Deadline for connecting and exchanging hello, also used for capability requests.
    pub startup_timeout: Duration,
    /// One deadline for shutdown, acknowledgement, and process exit.
    pub shutdown_timeout: Duration,
    /// Capture settings sent to the host. Omitted keys use the host's defaults.
    pub replay_settings: Value,
    /// Organize completed replays into per-game folders using their submission identity.
    pub organize_replays_by_game: bool,
    /// Enable the synthetic replay engine for integration tests.
    pub qa_fake_replay: bool,
}

impl EngineHostConfig {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            assembly: None,
            pipe_name: None,
            recovery: RecoveryPolicy {
                max_attempts: 3,
                initial_delay: Duration::from_millis(250),
                max_delay: Duration::from_secs(2),
            },
            stable_period: DEFAULT_STABLE_PERIOD,
            startup_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(2),
            replay_settings: json!({}),
            organize_replays_by_game: false,
            qa_fake_replay: false,
        }
    }

    /// Launches a framework-dependent EngineHost DLL using the given dotnet executable.
    pub fn for_dotnet(dotnet: impl Into<PathBuf>, assembly: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(dotnet);
        config.assembly = Some(assembly.into());
        config
    }
}

pub(super) struct WindowsSpawner {
    application: Vec<u16>,
    command_line: Vec<u16>,
    endpoint: Vec<u16>,
    startup_timeout: Duration,
    shutdown_timeout: Duration,
}

impl WindowsSpawner {
    pub(super) fn new(config: EngineHostConfig) -> io::Result<Self> {
        Self::with_args(config, "")
    }

    pub(super) fn for_replay(mut config: EngineHostConfig) -> io::Result<Self> {
        let args = if config.qa_fake_replay {
            " --qa-fake-replay"
        } else {
            " --require-obs"
        };
        // A capture host has up to 10 s to tear down OBS, followed by the
        // owner thread join and a bounded pipe write.
        config.shutdown_timeout = config.shutdown_timeout.max(Duration::from_secs(17));
        Self::with_args(
            config,
            &format!("{args} --client-pid {}", std::process::id()),
        )
    }

    fn with_args(config: EngineHostConfig, args: &str) -> io::Result<Self> {
        for timeout in [config.startup_timeout, config.shutdown_timeout] {
            if timeout.is_zero() || timeout > Duration::from_millis(u64::from(u32::MAX - 1)) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "Invalid EngineHost timeout",
                ));
            }
        }
        let name = match config.pipe_name {
            Some(name) => name,
            None => format!("shadowless-engine-{}", current_user_sid()?),
        };
        if name.contains('"') {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Invalid EngineHost pipe name",
            ));
        }
        let endpoint = pipe_name(Path::new(&format!("{PIPE_PREFIX}{name}")))?;
        let executable = path::absolute(config.executable)?;
        // The absolute application name selects the executable without a PATH search.
        // Pipe path validation excludes slashes, backslashes and embedded NULs.
        let mut command_line = OsString::from("\"");
        command_line.push(&executable);
        command_line.push("\"");
        if let Some(assembly) = config.assembly {
            let assembly = path::absolute(assembly)?;
            let bytes = assembly.as_os_str().as_encoded_bytes();
            if bytes.contains(&b'"') || bytes.ends_with(b"\\") {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "Invalid EngineHost assembly path",
                ));
            }
            command_line.push(" \"");
            command_line.push(assembly);
            command_line.push("\"");
        }
        command_line.push(format!("{args} --pipe \"{name}\""));
        Ok(Self {
            application: wide(executable.as_os_str())?,
            command_line: wide(&command_line)?,
            endpoint,
            startup_timeout: config.startup_timeout,
            shutdown_timeout: config.shutdown_timeout,
        })
    }

    fn launch(&self) -> io::Result<JobChild> {
        JobChild::spawn(&self.application, &self.command_line)
    }
}

impl ProcessSpawner for WindowsSpawner {
    type Process = WindowsHost;

    fn spawn(&mut self) -> io::Result<WindowsHost> {
        let child = self.launch()?;
        let deadline = Instant::now() + self.startup_timeout;
        let mut pipe = loop {
            child.ensure_alive()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "EngineHost pipe did not become available",
                ));
            }
            match connect_to_child(&self.endpoint, child.pid) {
                Ok(pipe) => break BufReader::new(pipe),
                Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock) => {
                    thread::sleep(CONNECT_RETRY.min(remaining));
                }
                Err(err) => return Err(err),
            }
        };
        child.ensure_alive()?;
        pipe.get_mut().set_deadline(deadline);
        writeln!(pipe.get_mut(), r#"{{"cmd":"hello","v":{VERSION}}}"#)?;
        let engine = hello_engine(&read_event(&mut pipe)?)?.to_owned();
        child.ensure_alive()?;
        Ok(WindowsHost {
            pipe,
            child,
            engine,
            request_timeout: self.startup_timeout,
            shutdown_timeout: self.shutdown_timeout,
        })
    }
}

pub(super) struct WindowsHost {
    pipe: BufReader<PipeStream>,
    child: JobChild,
    engine: String,
    request_timeout: Duration,
    shutdown_timeout: Duration,
}

impl HostProcess for WindowsHost {
    fn identity(&self) -> (u32, &str) {
        (self.child.pid, &self.engine)
    }

    fn check(&mut self) -> io::Result<()> {
        self.child.ensure_alive()?;
        let available =
            self.pipe.get_ref().pending_bytes().map_err(|err| {
                io::Error::new(err.kind(), format!("EngineHost pipe lost: {err}"))
            })?;
        if available != 0 || !self.pipe.buffer().is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Unsolicited EngineHost reply",
            ));
        }
        Ok(())
    }

    fn capabilities(&mut self) -> io::Result<Value> {
        let mut reply = self.exchange_request(&json!({"cmd": "caps"}))?;
        if reply["ev"] != "caps" || !reply["caps"].is_object() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Expected EngineHost caps reply",
            ));
        }
        Ok(reply["caps"].take())
    }

    fn exchange(&mut self, request: &Value) -> io::Result<Value> {
        let mut reply = self.exchange_request(request)?;
        if request["cmd"] == "caps" {
            audio::allow_audio_negotiation(&mut reply);
        }
        Ok(reply)
    }

    fn failure(&self) -> contracts::BackendError {
        contracts::BackendError::EngineCrashed {
            code: self.child.exit_code().ok().flatten().unwrap_or(-1),
        }
    }

    fn shutdown(&mut self) {
        let deadline = Instant::now() + self.shutdown_timeout;
        self.pipe.get_mut().set_deadline(deadline);
        if self
            .pipe
            .get_mut()
            .write_all(b"{\"cmd\":\"shutdown\"}\n")
            .is_ok()
            && read_event(&mut self.pipe).is_ok_and(|reply| reply["ev"] == "bye")
        {
            let _ = self.child.wait(millis_until(deadline));
        }
        // JobChild closes the job even if the protocol failed or the host didn't exit.
    }
}

impl WindowsHost {
    fn exchange_request(&mut self, request: &Value) -> io::Result<Value> {
        self.child.ensure_alive()?;
        let timeout = match request["cmd"].as_str() {
            Some("replay-start") => Duration::from_secs(36),
            Some("replay-save" | "replay-stop" | "status") => Duration::from_secs(16),
            _ => self.request_timeout,
        };
        let bytes = request.to_string();
        if bytes.len() > super::protocol::MAX_LINE_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "EngineHost request exceeds 64 KiB",
            ));
        }
        let pipe = self.pipe.get_mut();
        pipe.set_deadline(Instant::now() + timeout);
        writeln!(pipe, "{bytes}")?;
        read_event(&mut self.pipe)
    }
}

struct JobChild {
    job: Option<OwnedHandle>,
    process: OwnedHandle,
    pid: u32,
}

impl JobChild {
    fn spawn(application: &[u16], command_line: &[u16]) -> io::Result<Self> {
        // SAFETY: null attributes create an unnamed, non-inheritable job handle.
        let job = unsafe { owned(CreateJobObjectW(null(), null()))? };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle and initialized limit structure are live during the call.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        // Assign the job during process creation so Core can die at any point in launch.
        let job_handle = job.as_raw_handle();
        let attributes = ProcessAttributes::new()?;
        // SAFETY: job_handle outlives the attribute list and refers to a live, configured job.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.raw,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                (&raw const job_handle).cast(),
                size_of::<HANDLE>(),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.raw;
        let mut info = PROCESS_INFORMATION::default();
        let mut command_line = command_line.to_vec();
        // SAFETY: both strings are terminated, the command line is writable, and
        // startup, its attributes, and the output structure are live for the call.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful creation transfers ownership of both handles.
        let process = unsafe { owned(info.hProcess)? };
        drop(unsafe { owned(info.hThread)? });
        drop(attributes);
        Ok(Self {
            job: Some(job),
            process,
            pid: info.dwProcessId,
        })
    }

    fn wait(&self, timeout_ms: u32) -> io::Result<bool> {
        // SAFETY: the process handle remains live for the wait.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), timeout_ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            status => Err(io::Error::other(format!(
                "Unexpected EngineHost wait result {status}"
            ))),
        }
    }

    fn ensure_alive(&self) -> io::Result<()> {
        match self.exit_code()? {
            None => Ok(()),
            Some(code) => Err(io::Error::new(
                ErrorKind::BrokenPipe,
                format!("EngineHost exited ({code})"),
            )),
        }
    }

    fn exit_code(&self) -> io::Result<Option<i32>> {
        if !self.wait(0)? {
            return Ok(None);
        }
        let mut code = 0;
        // SAFETY: the process handle and the exit code pointer are live.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(code as i32))
    }
}

impl Drop for JobChild {
    fn drop(&mut self) {
        drop(self.job.take());
        let _ = self.wait(KILL_WAIT_MS);
    }
}

struct ProcessAttributes {
    raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}

impl ProcessAttributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: a null list queries the size needed for one attribute.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let raw = storage.as_mut_ptr().cast();
        // SAFETY: storage is aligned and spans at least the queried number of bytes.
        if unsafe { InitializeProcThreadAttributeList(raw, 1, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            raw,
            _storage: storage,
        })
    }
}

impl Drop for ProcessAttributes {
    fn drop(&mut self) {
        // SAFETY: the initialized list still points into its live backing storage.
        unsafe { DeleteProcThreadAttributeList(self.raw) };
    }
}

#[cfg(test)]
mod tests;
