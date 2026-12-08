use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{symlink, PermissionsExt},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process, thread,
    time::Duration,
};

pub(super) fn run(scenario: &str, output: &Path, socket: &Path, use_socket: bool) {
    let listener = if use_socket {
        let listener = UnixListener::bind(socket).unwrap();
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).unwrap();
        Some(listener)
    } else {
        fs::create_dir(output.join(".ipc")).unwrap();
        None
    };
    let attempts = output.join("requests");
    let clip = output.join("clip \"🚀\".mp4");
    let clip_json = clip
        .to_str()
        .unwrap()
        .replace('"', "\\\"")
        .replace('🚀', "\\ud83d\\ude80");
    let mut count = 0;
    let mut awaiting_probe = matches!(scenario, "backend" | "backend-crash" | "core-serve");
    if scenario == "backend" {
        fs::write(output.join("waiting-to-dispatch"), "").unwrap();
        wait_for(output, "dispatch");
    }

    loop {
        let (request, mut stream) = match &listener {
            Some(listener) => {
                let (stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&stream).read_line(&mut request).unwrap();
                (request, Reply::Socket(stream))
            }
            None => {
                let dir = output.join(".ipc");
                let next = if awaiting_probe { 0 } else { count + 1 };
                let request = format!("{next}.request");
                wait_for(&dir, &request);
                let request = fs::read_to_string(dir.join(request)).unwrap();
                (
                    request,
                    Reply::File {
                        file: File::create(dir.join(format!("{next}.reply"))).unwrap(),
                        done: dir.join(format!("{next}.done")),
                    },
                )
            }
        };
        if request.is_empty() {
            continue; // Listener probe.
        }
        if awaiting_probe {
            assert_eq!(request, "{\"id\":0,\"name\":\"shadowless-ready\"}\n");
            writeln!(
                stream,
                r#"{{"id":0,"result":"error","data":"unknown request name 'shadowless-ready'"}}"#
            )
            .unwrap();
            drop(stream);
            awaiting_probe = false;
            if scenario == "backend-crash" {
                wait_for(output, "exit");
                process::exit(42);
            }
            continue;
        }
        count += 1;
        fs::write(&attempts, count.to_string()).unwrap();
        let id = count;
        let name_and_data = match scenario {
            "markers" if count == 1 => r#""name":"start-replay-recording""#,
            "markers" => r#""name":"stop-replay-recording""#,
            "pause" => r#""name":"set-paused","data":true"#,
            "position" => r#""name":"shadowless-recording-position""#,
            "stop" | "failed-stop" | "crash-stop" | "replay-stop" => r#""name":"stop""#,
            "backend" | "core-serve" if count == 2 => r#""name":"stop""#,
            "slow" => r#""name":"save-replay","data":{"seconds":12,"restart-replay":false}"#,
            _ => r#""name":"save-replay""#,
        };
        assert_eq!(request, format!("{{\"id\":{id},{name_and_data}}}\n"));

        match scenario {
            "crash" => {
                drop(stream);
                process::exit(42);
            }
            "error" if count == 1 => {
                writeln!(
                    stream,
                    r#"{{"id":{id},"result":"error","data":"disk full"}}"#
                )
                .unwrap();
                continue;
            }
            "keyframe" => {
                eprintln!("gsr error: failed to save replay: failed to find a video keyframe. perhaps replay was saved too fast, before anything has been recorded");
                println!("gsr error: Failed to save replay");
                writeln!(
                    stream,
                    r#"{{"id":{id},"result":"error","data":"failed to save the replay"}}"#
                )
                .unwrap();
                continue;
            }
            "disconnect" | "timeout" => {
                write!(stream, r#"{{"id":{id},"result":"ok""#).unwrap();
                if scenario == "timeout" {
                    thread::sleep(Duration::from_millis(250));
                }
                drop(stream);
                fs::write(&clip, b"late clip").unwrap();
                println!("{}", clip.display());
                continue;
            }
            "position" => {
                let data = if count == 1 {
                    fs::write(&clip, b"recording").unwrap();
                    format!("1250000 {clip_json}")
                } else {
                    String::from("idle")
                };
                writeln!(stream, r#"{{"id":{id},"result":"ok","data":"{data}"}}"#).unwrap();
                continue;
            }
            "markers" if count == 1 => {
                writeln!(stream, r#"{{"id":{id},"result":"ok"}}"#).unwrap();
                wait_for(output, "release");
                eprintln!("gsr info: Started recording");
                continue;
            }
            "pause" => {
                writeln!(stream, r#"{{"id":{id},"result":"ok"}}"#).unwrap();
                wait_for(output, "release");
                eprintln!("gsr info: Paused");
                continue;
            }
            "markers" => eprintln!("gsr info: Stopped recording"),
            "failed-stop" => println!("gsr error: Failed to save recording"),
            "replay-stop" | "backend" | "core-serve" if name_and_data == r#""name":"stop""# => {
                writeln!(stream, r#"{{"id":{id},"result":"ok"}}"#).unwrap();
                return;
            }
            _ => {}
        }

        let reply_path = match scenario {
            "outside" | "symlink" => {
                let outside = output.with_extension("outside");
                fs::create_dir_all(&outside).unwrap();
                let outside = outside.join("clip.mp4");
                fs::write(&outside, b"outside").unwrap();
                if scenario == "symlink" {
                    symlink(outside, &clip).unwrap();
                    clip_json.clone()
                } else {
                    outside.to_str().unwrap().to_owned()
                }
            }
            "empty" => {
                fs::write(&clip, b"").unwrap();
                clip_json.clone()
            }
            "missing" => clip_json.clone(),
            _ => {
                fs::write(&clip, b"clip bytes").unwrap();
                clip_json.clone()
            }
        };
        println!("{}", clip.display());
        // Use a different field order and write the reply in two chunks.
        write!(stream, r#"{{ "data": "{reply_path}", "#).unwrap();
        if scenario == "slow" {
            fs::write(output.join("saving"), b"").unwrap();
            wait_for(output, "release");
        }
        let reply_id = if scenario == "wrong-id" { id + 1 } else { id };
        writeln!(stream, r#""id": {reply_id}, "result": "ok" }}"#).unwrap();
        match scenario {
            "stop" | "failed-stop" => return,
            "crash-stop" => process::exit(42),
            _ => {}
        }
    }
}

enum Reply {
    Socket(UnixStream),
    File { file: File, done: PathBuf },
}

impl Write for Reply {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Socket(stream) => stream.write(bytes),
            Self::File { file, .. } => file.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Socket(stream) => stream.flush(),
            Self::File { file, .. } => file.flush(),
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Self::File { done, .. } = self {
            fs::write(done, b"").unwrap();
        }
    }
}

fn wait_for(dir: &Path, file: &str) {
    while !dir.join(file).exists() {
        thread::sleep(Duration::from_millis(5));
    }
}
