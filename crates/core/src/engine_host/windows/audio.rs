use serde_json::Value;

pub(super) fn allow_audio_negotiation(reply: &mut Value) {
    if reply["ev"] != "caps" {
        return;
    }
    let Some(caps) = reply.get_mut("caps") else {
        return;
    };
    // On a supported OS the host cannot check source registration until OBS
    // starts. Let the track settings through so the host can probe the source
    // and report any mixed fallback in replay status.
    if caps["processAudioAvailability"] == "SourceUnavailable" && caps["obs"]["started"] == false {
        caps["processAudio"] = Value::Bool(true);
        caps["separateMic"] = Value::Bool(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn capabilities(os: &str, availability: &str, started: bool) -> Value {
        let available = availability == "Available";
        json!({
            "ev": "caps",
            "caps": {
                "os": os,
                "processAudioAvailability": availability,
                "processAudio": available,
                "separateMic": available,
                "tracks": 6,
                "obs": {"started": started}
            }
        })
    }

    #[test]
    fn supported_hosts_can_receive_tracks_before_loading_the_obs_source() {
        for os in ["10.0.20348", "10.0.22631"] {
            let mut reply = capabilities(os, "SourceUnavailable", false);
            allow_audio_negotiation(&mut reply);
            assert_eq!(reply["caps"]["processAudio"], true);
            assert_eq!(reply["caps"]["separateMic"], true);
            assert_eq!(reply["caps"]["tracks"], 6);
        }
    }

    #[test]
    fn confirmed_capabilities_are_preserved() {
        for original in [
            capabilities("10.0.19045", "UnsupportedWindowsVersion", false),
            capabilities("10.0.20347", "UnsupportedWindowsVersion", false),
            capabilities("10.0.22631", "SourceUnavailable", true),
            capabilities("10.0.22631", "Available", true),
            json!({"ev": "caps", "caps": {"processAudioAvailability": "SourceUnavailable"}}),
            json!({"ev": "error", "code": "unsupported"}),
        ] {
            let mut reply = original.clone();
            allow_audio_negotiation(&mut reply);
            assert_eq!(reply, original);
        }
    }
}
