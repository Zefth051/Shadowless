//! Windows-only capture choices shown in Settings -> Video: render GPU and display capture method.
//! Everything here is pure: the labels come from what the recorder host advertised, a saved choice that is no longer
//! advertised stays visible as such (an explicit choice is never silently shown as Automatic), and host error codes map
//! to actions the user can take.
use shadowless_client::WindowsCaptureCapabilities;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Choices {
    pub gpu: Vec<(String, String)>,
    pub method: Vec<(String, String)>,
    /// Both settings only take effect when the recorder host starts again.
    pub restart: bool,
    /// Some adapters share one identity (identical boards) and cannot be chosen individually.
    pub indistinguishable: usize,
    pub methods_verified: bool,
    /// Standing explanation for the Capture method row.
    pub note: String,
}

pub const MISSING_GPU: &str = "Saved GPU not detected";
pub const MISSING_GPU_NOTE: &str = "The saved capture GPU is not connected. Recording will not start on another GPU behind your back: reconnect it or choose Automatic.";

pub fn method_label(id: &str) -> &'static str {
    match id {
        "wgc" => "Windows Graphics Capture",
        "dxgi" => "Desktop Duplication (DXGI)",
        _ => "Automatic",
    }
}

pub fn choices(caps: &WindowsCaptureCapabilities) -> Choices {
    let mut gpu = vec![("auto".to_owned(), "Automatic".to_owned())];
    let mut indistinguishable = 0;
    for adapter in &caps.gpus {
        if !adapter.selectable { indistinguishable += 1; continue; }
        let drives = if adapter.owns_displays.is_empty() { "" } else { " · drives a display" };
        gpu.push((adapter.id.clone(), format!("{} · {}{drives}", adapter.name, adapter.kind)));
    }
    let mut method: Vec<(String, String)> = caps.capture_methods.iter()
        .filter(|m| matches!(m.as_str(), "auto" | "dxgi" | "wgc"))
        .map(|m| (m.clone(), method_label(m).to_owned())).collect();
    if method.is_empty() { method.push(("auto".into(), method_label("auto").into())); }
    let note = if let Some(reason) = &caps.border_reason {
        // The page has the translated text of both.
        if reason == "system" { "border-system" } else { "border-permission" }
    } else if indistinguishable > 0 {
        "Identical GPUs cannot be told apart, so they are not offered individually."
    } else if !caps.capture_methods_verified {
        "Capture methods are confirmed when the recorder starts."
    } else {
        ""
    };
    Choices {
        gpu, method, indistinguishable,
        restart: caps.gpu_restart_required || caps.capture_method_restart_required,
        methods_verified: caps.capture_methods_verified,
        note: note.into(),
    }
}

/// Label for the saved value. A saved adapter that is not currently advertised is reported as such.
pub fn current_gpu(choices: &Choices, saved: &str) -> String {
    choices.gpu.iter().find(|(id, _)| id == saved).map(|(_, l)| l.clone())
        .unwrap_or_else(|| MISSING_GPU.into())
}

pub fn current_method(choices: &Choices, saved: &str) -> String {
    choices.method.iter().find(|(id, _)| id == saved).map(|(_, l)| l.clone())
        .unwrap_or_else(|| format!("{} (not offered)", method_label(saved)))
}

/// An actionable sentence for a capture start error, if its text carries one of the host's typed codes.
pub fn hint(error: &str) -> Option<&'static str> {
    const HINTS: [(&str, &str); 7] = [
        ("gpu-unavailable", "The saved capture GPU is not available. Reconnect it or choose Automatic, then start Instant Clip again."),
        ("gpu-ambiguous", "Several identical GPUs match the saved choice, so none was used. Choose Automatic."),
        ("gpu-changed", "The recorder started on a different GPU than selected. Restart the recorder or choose Automatic."),
        ("gpu-video-init-failed", "The selected GPU could not start video capture. Choose Automatic or another GPU."),
        ("capture-method-unavailable", "This capture method cannot record the selected display with the chosen GPU. Choose Automatic or another method."),
        ("capture-method-init-failed", "The capture method failed to start. Choose Automatic or another method."),
        ("capture-display-unavailable", "The selected display is not available to the recorder. Choose Automatic or another display."),
    ];
    HINTS.iter().find(|(code, _)| error.contains(code)).map(|(_, text)| *text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shadowless_client::WindowsGpu;

    fn gpu(id: &str, name: &str, kind: &str, selectable: bool, owns: &[&str]) -> WindowsGpu {
        WindowsGpu { id: id.into(), name: name.into(), vendor_id: 1, device_id: 2, subsystem_id: 3, luid: "1".into(),
            kind: kind.into(), owns_displays: owns.iter().map(|s| (*s).into()).collect(), selectable }
    }
    fn caps(gpus: Vec<WindowsGpu>, methods: &[&str]) -> WindowsCaptureCapabilities {
        WindowsCaptureCapabilities {
            gpus, capture_methods: methods.iter().map(|s| (*s).into()).collect(), capture_methods_verified: false,
            gpu_restart_required: true, capture_method_restart_required: true, render_adapter_id: None,
            render_adapter_luid: None, active_capture_method: None, border_reason: None, encoder_device: None, active_encoder: None, encoders: None,
        }
    }

    #[test]
    fn automatic_is_first_and_only_detected_choices_are_offered() {
        let c = choices(&caps(vec![
            gpu("a", "Intel Graphics", "integrated", true, &["\\\\.\\DISPLAY1"]),
            gpu("b", "NVIDIA GTX", "discrete", true, &[]),
            gpu("t", "Twin", "discrete", false, &[]),
        ], &["auto", "dxgi", "bogus"]));
        assert_eq!(c.gpu[0], ("auto".into(), "Automatic".into()));
        assert_eq!(c.gpu.len(), 3, "the unselectable twin is not offered");
        assert_eq!(c.gpu[1].1, "Intel Graphics · integrated · drives a display");
        assert_eq!(c.gpu[2].1, "NVIDIA GTX · discrete");
        assert_eq!(c.indistinguishable, 1);
        assert_eq!(c.method.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["auto", "dxgi"], "only advertised, known methods");
        assert!(c.restart && !c.methods_verified);
    }

    #[test]
    fn a_border_that_windows_kept_is_explained() {
        let mut caps = caps(vec![], &["auto", "wgc"]);
        caps.capture_methods_verified = true;
        assert_eq!(choices(&caps).note, "");
        for (reason, note) in [("system", "border-system"), ("permission", "border-permission")] {
            caps.border_reason = Some(reason.into());
            assert_eq!(choices(&caps).note, note);
        }
    }

    #[test]
    fn a_missing_saved_choice_is_shown_as_missing_not_as_automatic() {
        let c = choices(&caps(vec![gpu("a", "Intel", "integrated", true, &[])], &["auto", "wgc"]));
        assert_eq!(current_gpu(&c, "auto"), "Automatic");
        assert_eq!(current_gpu(&c, "a"), "Intel · integrated");
        assert_eq!(current_gpu(&c, "pci:gone"), MISSING_GPU);
        assert_eq!(current_method(&c, "wgc"), "Windows Graphics Capture");
        assert_eq!(current_method(&c, "dxgi"), "Desktop Duplication (DXGI) (not offered)");
    }

    #[test]
    fn every_host_code_has_an_action_and_other_errors_have_none() {
        for code in ["gpu-unavailable", "gpu-ambiguous", "gpu-changed", "capture-method-unavailable"] {
            let text = format!("Could not start Instant Replay: {code}: detail");
            assert!(hint(&text).is_some_and(|h| h.contains("Automatic") || h.contains("Restart")), "{code}");
        }
        assert_eq!(hint("Recorder exited unexpectedly (-1)"), None);
    }
}
