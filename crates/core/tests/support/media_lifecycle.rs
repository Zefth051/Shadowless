use super::{attach_io, receive, send, AudioPlan, Core, Feed, MockBackend};
use crate::ipc::unix::ShutdownSignals;
use shadowless_media::ToolPaths;
use std::fs::{self, File};
use std::io::{self, BufReader, ErrorKind};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CHILD_DIR: &str = "SHADOWLESS_TEST_MEDIA_CORE_DIR";
const SUBREAPER: &str = "SHADOWLESS_TEST_MEDIA_SUBREAPER";
const CORE_TEST: &str = "ipc::core::tests::media_lifecycle::media_core_process";
const LIFECYCLE_TEST: &str = "ipc::core::tests::media_lifecycle::exports_stop_with_core";

#[test]
fn media_core_process() {
    let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let signals = ShutdownSignals::install().unwrap();
    let clips = dir.join("clips");
    let (mut core, inbox) =
        Core::new(Box::new(MockBackend::new(clips.clone())), AudioPlan::Mixed).unwrap();
    core.media.tools.ffmpeg = dir.join("slow-ffmpeg");
    // stdin is one endpoint of a full-duplex Unix socket pair. Duplicate it
    // close-on-exec, so the media child cannot keep the IPC endpoints alive.
    let socket = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    assert!(socket >= 0, "{}", io::Error::last_os_error());
    let socket = unsafe { File::from_raw_fd(socket) };
    let _io = attach_io(
        socket.try_clone().unwrap(),
        socket,
        Feed::Control,
        inbox,
        drop,
    )
    .unwrap();
    signals.run(core.with_clips_dir(clips)).unwrap();
}

struct Process(Child);

impl Process {
    fn wait(&mut self) -> ExitStatus {
        eventually("Core exit", || self.0.try_wait().unwrap())
    }

    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, signal) }, 0);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn start_core(dir: &Path) -> (Process, BufReader<File>) {
    let (peer, core) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    let pid = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CORE_TEST, "--nocapture"])
        .env(CHILD_DIR, dir)
        .env_remove("SHADOWLESS_RECOVERY_DIR")
        .stdin(Stdio::from(OwnedFd::from(core)))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut peer = BufReader::new(File::from(OwnedFd::from(peer)));
    send(&mut peer, "caps");
    assert!(receive(&mut peer).starts_with("caps "));
    (Process(pid), peer)
}

fn staged_files(dir: &Path) -> Vec<PathBuf> {
    let mut stages: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with(".shadowless-trim-owned-")
                || (name.starts_with(".shadowless-recovery-") && name.ends_with(".tmp"))
        })
        .collect();
    stages.sort();
    stages
}

#[test]
fn exports_stop_with_core() {
    if std::env::var_os(SUBREAPER).is_none() {
        // Isolate PR_SET_CHILD_SUBREAPER from the other tests and reap the
        // orphaned child ourselves even when PID 1 in the test container won't.
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", LIFECYCLE_TEST, "--nocapture"])
            .env(SUBREAPER, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        );
        return;
    }
    for tool in ["ffmpeg", "ffprobe"] {
        match Command::new(tool).arg("-version").output() {
            Ok(result) => assert!(result.status.success(), "{tool} failed"),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                eprintln!("{tool} missing, skipping media lifecycle test");
                return;
            }
            Err(error) => panic!("{tool}: {error}"),
        }
    }
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let tmp = tempfile::tempdir().unwrap();
    let clips = tmp.path().join("clips");
    let game = clips.join("game");
    fs::create_dir_all(&game).unwrap();
    let source = game.join("clip.mp4");
    let tools = ToolPaths::default();
    assert!(Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=10",
            "-t",
            "2",
            "-c:v",
            "mpeg4"
        ])
        .arg(&source)
        .status()
        .unwrap()
        .success());
    let original = fs::read(&source).unwrap();
    let wrapper = tmp.path().join("slow-ffmpeg");
    let pid_file = wrapper.with_extension("pid");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$$" > "$0.pid"
exec ffmpeg -readrate 0.02 "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut unrelated = Process(
        Command::new(&tools.ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=1",
                "-f",
                "null",
                "-",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let keep = game.join(".shadowless-trim-legacy");
    fs::write(&keep, "no ownership record").unwrap();
    let similarly_named = clips.join(".shadowless-trim-owned-0000000000000000.part");
    fs::write(&similarly_named, "unrelated file").unwrap();
    fs::write(
        similarly_named.with_extension("lease"),
        "unrelated contents",
    )
    .unwrap();

    for (signal, replace, cancel) in [
        (None, false, true),
        (None, true, false),
        (Some(libc::SIGTERM), false, false),
        (Some(libc::SIGINT), false, false),
        (Some(libc::SIGKILL), false, false),
        (Some(libc::SIGKILL), true, false),
    ] {
        let (mut core, mut peer) = start_core(tmp.path());
        send(
            &mut peer,
            if replace {
                "replace game/clip.mp4 0 1000"
            } else {
                "trim game/clip.mp4 0 1000"
            },
        );
        let (pid, proc_dir) = eventually("running export FFmpeg", || {
            let pid = fs::read_to_string(&pid_file)
                .ok()?
                .trim()
                .parse::<i32>()
                .ok()?;
            let proc_dir = PathBuf::from(format!("/proc/{pid}"));
            (fs::read_to_string(proc_dir.join("comm")).ok()?.trim() == "ffmpeg")
                .then_some((pid, proc_dir))
        });
        let active = staged_files(&game);
        assert!(!active.is_empty(), "FFmpeg started without staging");
        if replace {
            for fd in fs::read_dir(proc_dir.join("fd")).unwrap().flatten() {
                if let Ok(path) = fs::read_link(fd.path()) {
                    assert!(
                        !path.ends_with(".shadowless-recovery/lock"),
                        "inherited {path:?}"
                    );
                }
            }
        }
        if signal == Some(libc::SIGKILL) && !replace {
            let (mut second, mut second_peer) = start_core(tmp.path());
            assert!(
                active.iter().all(|path| path.is_file()),
                "live stages were swept"
            );
            send(&mut second_peer, "quit");
            assert_eq!(receive(&mut second_peer), "bye");
            assert!(second.wait().success());
        }

        if let Some(signal) = signal {
            core.signal(signal);
        } else {
            if cancel {
                // Same-connection cancellation still emits replies in FIFO order.
                send(&mut peer, "cancel-trim");
                assert_eq!(receive(&mut peer), "err Media operation cancelled");
                assert_eq!(receive(&mut peer), "ok");
                assert!(staged_files(&game).is_empty());
                assert!(!proc_dir.exists(), "explicit cancel left an unreaped child");
            }
            send(&mut peer, "quit");
            assert_eq!(receive(&mut peer), "bye");
        }
        let status = core.wait();
        if signal == Some(libc::SIGKILL) {
            assert_eq!(status.signal(), signal);
            let status = eventually("parent-death SIGKILL", || {
                let mut status = 0;
                let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                assert!(waited >= 0, "waitpid: {}", io::Error::last_os_error());
                (waited == pid).then_some(status)
            });
            assert!(libc::WIFSIGNALED(status));
            assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
            assert_eq!(staged_files(&game), active);
            let (mut restarted, mut peer) = start_core(tmp.path());
            send(&mut peer, "recovery usage");
            let usage = receive(&mut peer);
            let usage: serde_json::Value =
                serde_json::from_str(usage.strip_prefix("recovery ").unwrap()).unwrap();
            assert_eq!(usage["count"], 0);
            send(&mut peer, "quit");
            assert_eq!(receive(&mut peer), "bye");
            assert!(restarted.wait().success());
        } else {
            assert!(status.success(), "{status}");
        }
        assert!(!proc_dir.exists(), "export child was not reaped");
        assert!(staged_files(&game).is_empty());
        assert_eq!(fs::read(&source).unwrap(), original);
        assert!(!game.join("clip_trimmed.mp4").exists());
        assert_eq!(fs::read_to_string(&keep).unwrap(), "no ownership record");
        assert_eq!(
            fs::read_to_string(&similarly_named).unwrap(),
            "unrelated file"
        );
        assert_eq!(
            fs::read_to_string(similarly_named.with_extension("lease")).unwrap(),
            "unrelated contents"
        );
        assert!(
            unrelated.0.try_wait().unwrap().is_none(),
            "unrelated FFmpeg exited"
        );
        fs::remove_file(&pid_file).unwrap();
    }
}
