use crate::BackendError;
#[cfg(unix)]
use crate::Request;
#[cfg(unix)]
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const MAX_REQUEST: usize = 4096;
// Matches the existing Qt client's receive limit.
#[cfg(unix)]
const MAX_REPLY: usize = 65_536;
#[cfg(unix)]
const READY_PROBE: &str = "{\"id\":0,\"name\":\"shadowless-ready\"}\n";

#[cfg(unix)]
pub(crate) fn probe(socket: &Path, timeout: Duration) -> Result<(), BackendError> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| BackendError::Transient(format!("Cannot connect to GSR: {err}")))?;
    probe_on(&mut stream, timeout)
}

#[cfg(unix)]
pub(crate) fn probe_on(
    connection: &mut impl Connection,
    timeout: Duration,
) -> Result<(), BackendError> {
    // GSR binds before capture setup and starts dispatching requests afterwards.
    match exchange_on(connection, 0, READY_PROBE, timeout) {
        Err(BackendError::Transient(message))
            if message == "unknown request name 'shadowless-ready'" =>
        {
            Ok(())
        }
        Err(error) => Err(BackendError::Transient(format!(
            "GSR readiness probe failed: {error}"
        ))),
        Ok(_) => Err(BackendError::Transient(
            "Unexpected GSR readiness reply".into(),
        )),
    }
}

#[cfg(unix)]
pub(crate) fn exchange(
    socket: &Path,
    id: i64,
    request: Request,
    timeout: Duration,
) -> Result<Option<String>, BackendError> {
    let request = frame(request_json(id, request))?;
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| BackendError::Transient(format!("Cannot connect to GSR: {err}")))?;
    exchange_on(&mut stream, id, &request, timeout)
}

#[cfg(unix)]
pub(crate) trait Connection {
    fn write_chunk(&mut self, bytes: &[u8], timeout: Duration) -> io::Result<usize>;
    fn read_chunk(&mut self, bytes: &mut [u8], timeout: Duration) -> io::Result<usize>;
}

#[cfg(unix)]
impl Connection for UnixStream {
    fn write_chunk(&mut self, bytes: &[u8], timeout: Duration) -> io::Result<usize> {
        self.set_write_timeout(Some(timeout))?;
        self.write(bytes)
    }

    fn read_chunk(&mut self, bytes: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.set_read_timeout(Some(timeout))?;
        self.read(bytes)
    }
}

#[cfg(all(unix, test))]
pub(crate) fn exchange_with(
    connection: &mut impl Connection,
    id: i64,
    request: Request,
    timeout: Duration,
) -> Result<Option<String>, BackendError> {
    exchange_on(connection, id, &frame(request_json(id, request))?, timeout)
}

#[cfg(unix)]
fn exchange_on(
    stream: &mut impl Connection,
    id: i64,
    request: &str,
    timeout: Duration,
) -> Result<Option<String>, BackendError> {
    // Our first write is the point at which the outcome can become ambiguous.
    let started = Instant::now();
    let unknown = |reason: String| BackendError::UnknownResult { id, reason };
    let mut remaining = request.as_bytes();
    while !remaining.is_empty() {
        let left = time_left(started, timeout).map_err(|e| unknown(e.to_string()))?;
        match stream.write_chunk(remaining, left) {
            Ok(0) => return Err(unknown("GSR socket closed while writing".into())),
            Ok(written) => remaining = &remaining[written..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unknown(e.to_string())),
        }
    }
    let line = read_reply(stream, started, timeout).map_err(|e| unknown(e.to_string()))?;
    let (success, data) =
        parse_reply(&line, id).ok_or_else(|| unknown("Invalid GSR reply".into()))?;
    if success {
        Ok(data)
    } else {
        Err(BackendError::Transient(
            data.unwrap_or_else(|| "GSR rejected the request".into()),
        ))
    }
}

#[cfg(unix)]
fn time_left(started: Instant, timeout: Duration) -> io::Result<Duration> {
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GSR request timed out",
        ));
    }
    Ok(remaining)
}

#[cfg(unix)]
fn request_json(id: i64, request: Request) -> String {
    let (name, data) = match request {
        Request::SaveReplay {
            seconds,
            restart_replay,
        } => {
            let data = match (seconds, restart_replay) {
                (None, None) => None,
                (Some(seconds), None) => Some(format!(r#"{{"seconds":{seconds}}}"#)),
                (None, Some(restart)) => Some(format!(r#"{{"restart-replay":{restart}}}"#)),
                (Some(seconds), Some(restart)) => Some(format!(
                    r#"{{"seconds":{seconds},"restart-replay":{restart}}}"#
                )),
            };
            ("save-replay", data)
        }
        Request::StartReplayRecording => ("start-replay-recording", None),
        Request::ToggleReplayRecording => ("toggle-replay-recording", None),
        Request::StopReplayRecording => ("stop-replay-recording", None),
        Request::SetPaused(paused) => ("set-paused", Some(paused.to_string())),
        Request::TogglePause => ("toggle-pause", None),
        Request::RecordingPosition => ("shadowless-recording-position", None),
        Request::Stop => ("stop", None),
    };
    match data {
        Some(data) => format!(r#"{{"id":{id},"name":"{name}","data":{data}}}"#),
        None => format!(r#"{{"id":{id},"name":"{name}"}}"#),
    }
}

fn frame(mut json: String) -> Result<String, BackendError> {
    if json.len() > MAX_REQUEST {
        return Err(BackendError::Transient(
            "GSR request exceeds 4096 bytes".into(),
        ));
    }
    json.push('\n');
    Ok(json)
}

#[cfg(unix)]
fn read_reply(
    stream: &mut impl Connection,
    started: Instant,
    timeout: Duration,
) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = match stream.read_chunk(&mut chunk, time_left(started, timeout)?) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "GSR disconnected before sending a complete reply",
                ))
            }
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "GSR request timed out",
                ));
            }
            Err(err) => return Err(err),
        };
        time_left(started, timeout)?;
        let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(count);
        if bytes.len() + end > MAX_REPLY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GSR reply is too large",
            ));
        }
        bytes.extend_from_slice(&chunk[..end]);
        if newline.is_some() {
            return String::from_utf8(bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
        }
    }
}

// Decode the flat reply schema from ipc_client_send_reply in GSR's ipc.c.
fn parse_reply(line: &str, expected_id: i64) -> Option<(bool, Option<String>)> {
    let mut json = Json(line);
    json.take('{')?;
    let (mut id, mut success, mut data) = (None, None, None);
    loop {
        let key = json.string()?;
        json.take(':')?;
        match key.as_str() {
            "id" if id.is_none() => id = Some(json.integer()?),
            "result" if success.is_none() => {
                success = Some(match json.string()?.as_str() {
                    "ok" => true,
                    "error" => false,
                    _ => return None,
                });
            }
            "data" if data.is_none() => {
                json.whitespace();
                data = Some(if let Some(rest) = json.0.strip_prefix("null") {
                    json.0 = rest;
                    None
                } else {
                    Some(json.string()?)
                });
            }
            _ => return None,
        }
        if json.take('}').is_some() {
            break;
        }
        json.take(',')?;
    }
    json.whitespace();
    if !json.0.is_empty() || id != Some(expected_id) {
        return None;
    }
    Some((success?, data.flatten()))
}

struct Json<'a>(&'a str);

impl Json<'_> {
    fn whitespace(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn take(&mut self, ch: char) -> Option<()> {
        self.whitespace();
        self.0 = self.0.strip_prefix(ch)?;
        Some(())
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.0.chars().next()?;
        self.0 = &self.0[ch.len_utf8()..];
        Some(ch)
    }

    fn integer(&mut self) -> Option<i64> {
        self.whitespace();
        let digits = self.0.strip_prefix('-').unwrap_or(self.0);
        let count = digits.bytes().take_while(u8::is_ascii_digit).count();
        if count == 0 || (count > 1 && digits.starts_with('0')) {
            return None;
        }
        let end = self.0.len() - digits.len() + count;
        let value = self.0[..end].parse().ok()?;
        self.0 = &self.0[end..];
        Some(value)
    }

    fn string(&mut self) -> Option<String> {
        self.take('"')?;
        let mut string = String::new();
        loop {
            match self.next()? {
                '"' => return Some(string),
                '\\' => string.push(self.escape()?),
                ch if ch < '\u{20}' => return None,
                ch => string.push(ch),
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        Some(match self.next()? {
            ch @ ('"' | '\\' | '/') => ch,
            'b' => '\x08',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => {
                let first = self.hex_quad()?;
                if (0xd800..=0xdbff).contains(&first) {
                    self.0 = self.0.strip_prefix("\\u")?;
                    let second = self.hex_quad()?;
                    if !(0xdc00..=0xdfff).contains(&second) {
                        return None;
                    }
                    char::from_u32(0x10000 + ((first - 0xd800) << 10) + second - 0xdc00)?
                } else {
                    char::from_u32(first)?
                }
            }
            _ => return None,
        })
    }

    fn hex_quad(&mut self) -> Option<u32> {
        let mut value = 0;
        for _ in 0..4 {
            value = value * 16 + self.next()?.to_digit(16)?;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_limit_counts_payload_bytes_and_excludes_lf() {
        let payload = "é".repeat(2048);
        let json = format!(r#"{{"id":1,"name":"{}"}}"#, &payload[20..]);
        assert_eq!(json.len(), 4094);
        assert_eq!(frame(format!("{json}  ")).unwrap().len(), 4097);
        assert!(frame(format!("{json}   ")).is_err());
    }

    #[test]
    fn reply_rejects_bad_field_types_and_invalid_json() {
        for line in [
            r#"{"id":"1","result":"ok"}"#,
            r#"{"id":01,"result":"ok"}"#,
            r#"{"id":1,"result":"ok","data":true}"#,
            r#"{"id":1,"result":"ok","data":null,"data":"second"}"#,
            r#"{"id":1,"result":"ok","data":"\ud800"}"#,
            r#"{"id":1,"result":"ok","data":"\ud800\u0020"}"#,
            r#"{"id":1,"result":"ok","data":"\q"}"#,
            r#"{"id":1,"result":"ok",}"#,
            r#"{"id":1,"result":"ok"} extra"#,
            r#"{"id":1,"result":"queued"}"#,
        ] {
            assert_eq!(parse_reply(line, 1), None, "{line}");
        }
        assert_eq!(
            parse_reply(
                r#"{"id":-9223372036854775808,"result":"ok","data":null}"#,
                i64::MIN
            ),
            Some((true, None)),
        );
    }
}
