use crate::Event;
use std::{
    fs::{self, DirBuilder},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

pub(crate) struct Recorder {
    child: Child,
    pub(crate) logs: Receiver<Event>,
    runtime: RuntimeDir,
}

impl Recorder {
    pub(crate) fn spawn(mut command: Command, levels: Option<&contracts::AudioLevels>) -> io::Result<Self> {
        let runtime = RuntimeDir::create()?;
        if let Some(levels) = levels {
            let path = runtime.0.join("audio-levels");
            crate::audio::write_levels(&path, levels)?;
            command.env("SHADOWLESS_AUDIO_LEVELS_FILE", path);
        }
        let child = command
            .arg("-ipc")
            .arg(runtime.socket())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (tx, logs) = mpsc::channel();
        let mut recorder = Self {
            child,
            logs,
            runtime,
        };
        let stdout = recorder.child.stdout.take().expect("stdout was piped");
        let stderr = recorder.child.stderr.take().expect("stderr was piped");
        thread::Builder::new().spawn({
            let tx = tx.clone();
            move || read_log(stdout, tx)
        })?;
        thread::Builder::new().spawn(move || read_log(stderr, tx))?;
        Ok(recorder)
    }

    pub(crate) fn levels_path(&self) -> PathBuf {
        self.runtime.0.join("audio-levels")
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.runtime.socket()
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Normal shutdown uses IPC. This is the fallback for an abandoned session.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RuntimeDir(PathBuf);

impl RuntimeDir {
    fn create() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            // Keep the path short enough for sockaddr_un, independently of XDG_RUNTIME_DIR.
            let path = Path::new("/tmp").join(format!(
                "shadowless-gsr-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn socket(&self) -> PathBuf {
        self.0.join("gsr.sock")
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_log(pipe: impl Read, tx: Sender<Event>) {
    if let Err(err) = read_markers(BufReader::new(pipe), &tx) {
        let _ = tx.send(Event::Diagnostic(format!("Cannot read GSR log: {err}")));
    }
}

fn read_markers(mut pipe: impl BufRead, tx: &Sender<Event>) -> io::Result<()> {
    const LINE_LIMIT: usize = 4096;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = pipe
            .by_ref()
            .take((LINE_LIMIT + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        if line.len() > LINE_LIMIT {
            if !line.ends_with(b"\n") {
                pipe.skip_until(b'\n')?;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches(['\r', '\n']);
        let event = match line {
            "gsr info: Started recording" => Event::RecordingChanged(true),
            "gsr info: Stopped recording" => Event::RecordingChanged(false),
            "gsr info: Paused" => Event::PauseChanged(true),
            "gsr info: Unpaused" => Event::PauseChanged(false),
            "gsr info: shadowless-kms-auth: begin" => Event::AuthenticationChanged(true),
            "gsr info: shadowless-kms-auth: end" => Event::AuthenticationChanged(false),
            "gsr info: shadowless-audio-finalizing: progress" => Event::FinalizationProgress,
            "gsr error: Failed to start recording"
            | "gsr error: Failed to save recording"
            | "gsr error: Failed to save replay" => Event::Diagnostic(line.into()),
            line if line.starts_with("gsr error: failed to save replay:") || crate::capture::is_codec_fallback(line) => {
                Event::Diagnostic(line.into())
            }
            // Bare paths (including signal-triggered saves) cannot confirm an IPC request.
            _ => continue,
        };
        if tx.send(event).is_err() {
            return Ok(());
        }
    }
}
