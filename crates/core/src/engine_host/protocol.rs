use serde_json::Value;
use std::io::{self, BufRead, ErrorKind};

pub(super) const VERSION: u64 = 1;
pub(super) const MAX_LINE_BYTES: usize = 64 * 1024;

pub(super) fn read_event(reader: &mut impl BufRead) -> io::Result<Value> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "EngineHost pipe closed",
            ));
        }
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let bytes = newline.unwrap_or(buffer.len());
        if bytes > MAX_LINE_BYTES - line.len() {
            return Err(invalid_data("EngineHost reply exceeds 64 KiB"));
        }
        line.extend_from_slice(&buffer[..bytes]);
        reader.consume(bytes + usize::from(newline.is_some()));
        if newline.is_some() {
            return serde_json::from_slice(&line)
                .map_err(|err| invalid_data(format!("Malformed EngineHost reply: {err}")));
        }
    }
}

pub(super) fn hello_engine(reply: &Value) -> io::Result<&str> {
    if reply["ev"] == "error" && reply["code"] == "version" {
        return Err(invalid_data("EngineHost rejected protocol version 1"));
    }
    if reply["ev"] != "hello" {
        return Err(invalid_data("Expected EngineHost hello reply"));
    }
    if reply["v"].as_u64() != Some(VERSION) {
        return Err(invalid_data("EngineHost protocol version mismatch"));
    }
    reply["engine"]
        .as_str()
        .ok_or_else(|| invalid_data("EngineHost hello is missing its engine name"))
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::BufReader;

    #[test]
    fn validates_hello_version_and_engine() {
        assert_eq!(
            hello_engine(&json!({"ev": "hello", "v": 1, "engine": "fake"})).unwrap(),
            "fake"
        );
        for reply in [
            json!({"ev": "hello", "v": 2, "engine": "fake"}),
            json!({"ev": "error", "code": "version", "supported": 2}),
            json!({"ev": "hello", "v": 1}),
            json!({"ev": "status", "v": 1, "engine": "fake"}),
        ] {
            assert_eq!(
                hello_engine(&reply).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn bounds_each_line_and_retains_the_next_reply() {
        let mut bytes = vec![b' '; MAX_LINE_BYTES - 2];
        bytes.extend_from_slice(b"{}\n{\"ev\":\"bye\"}\n");
        let mut reader = BufReader::with_capacity(31, bytes.as_slice());
        assert_eq!(read_event(&mut reader).unwrap(), json!({}));
        assert_eq!(read_event(&mut reader).unwrap(), json!({"ev": "bye"}));

        for bytes in [vec![b' '; MAX_LINE_BYTES + 1], b"{broken}\n".to_vec()] {
            let mut reader = BufReader::with_capacity(31, bytes.as_slice());
            assert_eq!(
                read_event(&mut reader).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        assert_eq!(
            read_event(&mut &b"{}"[..]).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }
}
