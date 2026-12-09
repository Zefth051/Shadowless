//! Which monitor should the layer-shell dashboard open on? Wayland has no portable "where is the cursor" query, so
//! this asks the compositor through its own READ-ONLY IPC (Hyprland: cursorpos + monitors, sway: focused output) and
//! returns the wl_output name. Anything unknown yields `None`: the compositor then places the surface itself.
//! Nothing here changes compositor state or configuration.
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Name of the output the pointer is on, or the focused one when the compositor cannot tell.
pub fn pointer_output_name() -> Option<String> {
    if let Ok(signature) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
        let path = format!("{dir}/hypr/{signature}/.socket.sock");
        let cursor = hypr_request(&path, "j/cursorpos")?;
        let monitors = hypr_request(&path, "j/monitors")?;
        return hypr_pick(&cursor, &monitors);
    }
    if let Ok(path) = std::env::var("SWAYSOCK") {
        return sway_focused(&path);
    }
    None
}

fn hypr_request(path: &str, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    stream.set_write_timeout(Some(Duration::from_millis(300))).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.take(1 << 20).read_to_string(&mut reply).ok()?;
    Some(reply)
}

/// Pure selection: the monitor whose logical rectangle contains the cursor (Hyprland reports physical pixel sizes
/// plus a scale and a rotation; cursor coordinates are in the global logical space).
pub fn hypr_pick(cursor: &str, monitors: &str) -> Option<String> {
    let cursor: Value = serde_json::from_str(cursor).ok()?;
    let (x, y) = (cursor.get("x")?.as_f64()?, cursor.get("y")?.as_f64()?);
    let monitors: Value = serde_json::from_str(monitors).ok()?;
    monitors.as_array()?.iter().find_map(|m| {
        let scale = m.get("scale").and_then(Value::as_f64).filter(|s| *s > 0.0).unwrap_or(1.0);
        let (mut w, mut h) = (m.get("width")?.as_f64()?, m.get("height")?.as_f64()?);
        if matches!(m.get("transform").and_then(Value::as_i64), Some(1 | 3 | 5 | 7)) {
            std::mem::swap(&mut w, &mut h);
        }
        let (left, top) = (m.get("x")?.as_f64()?, m.get("y")?.as_f64()?);
        (x >= left && x < left + w / scale && y >= top && y < top + h / scale).then(|| m.get("name")?.as_str().map(str::to_owned))?
    })
}

fn sway_focused(path: &str) -> Option<String> {
    let mut stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    stream.set_write_timeout(Some(Duration::from_millis(300))).ok()?;
    let mut message = b"i3-ipc".to_vec();
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.extend_from_slice(&3u32.to_ne_bytes()); // GET_OUTPUTS
    stream.write_all(&message).ok()?;
    let mut header = [0u8; 14];
    stream.read_exact(&mut header).ok()?;
    let length = u32::from_ne_bytes(header[6..10].try_into().ok()?) as usize;
    if length > 1 << 20 {
        return None;
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    sway_pick(std::str::from_utf8(&body).ok()?)
}

pub fn sway_pick(outputs: &str) -> Option<String> {
    let outputs: Value = serde_json::from_str(outputs).ok()?;
    outputs.as_array()?.iter().find(|o| o.get("focused").and_then(Value::as_bool) == Some(true) && o.get("active").and_then(Value::as_bool) != Some(false))
        .and_then(|o| o.get("name")?.as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    const MONITORS: &str = r#"[
      {"name":"DP-1","x":0,"y":0,"width":3840,"height":2160,"scale":2.0,"transform":0},
      {"name":"HDMI-A-1","x":1920,"y":0,"width":1080,"height":1920,"scale":1.0,"transform":1}]"#;
    #[test]
    fn cursor_picks_the_scaled_and_rotated_monitors() {
        assert_eq!(hypr_pick(r#"{"x":100,"y":100}"#, MONITORS).as_deref(), Some("DP-1"));
        assert_eq!(hypr_pick(r#"{"x":1919.5,"y":1079}"#, MONITORS).as_deref(), Some("DP-1"));
        // Rotated 1080x1920 becomes 1920 wide x 1080 tall in logical space.
        assert_eq!(hypr_pick(r#"{"x":2000,"y":1000}"#, MONITORS).as_deref(), Some("HDMI-A-1"));
        assert_eq!(hypr_pick(r#"{"x":9000,"y":0}"#, MONITORS), None);
        assert_eq!(hypr_pick("garbage", MONITORS), None);
    }
    #[test]
    fn sway_focused_output_only() {
        assert_eq!(sway_pick(r#"[{"name":"A","focused":false,"active":true},{"name":"B","focused":true,"active":true}]"#).as_deref(), Some("B"));
        assert_eq!(sway_pick(r#"[{"name":"A","focused":false}]"#), None);
    }
}
