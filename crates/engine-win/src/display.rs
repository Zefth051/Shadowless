//! Multi-monitor enumeration via `QueryDisplayConfig` + `EnumDisplayMonitors`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MonitorInfo {
    /// Persistent EDID + target identifier (survives reboots and hotplug reordering).
    pub id: String,
    /// Friendly device name reported by Windows display config.
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub left: i32,
    pub top: i32,
    pub primary: bool,
}

#[cfg(windows)]
mod win {
    use super::MonitorInfo;
    use windows::core::BOOL;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TARGET_DEVICE_NAME,
        QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetDeviceCaps, GetMonitorInfoW, MonitorFromPoint, HDC, HMONITOR,
        MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, VREFRESH,
    };

    struct EnumEntry {
        left: i32,
        top: i32,
        width: u32,
        height: u32,
        primary: bool,
        device_name: String,
    }

    unsafe extern "system" fn collect_monitor(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<EnumEntry>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmonitor, (&mut info.monitorInfo) as *mut MONITORINFO) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
            out.push(EnumEntry {
                left: r.left,
                top: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
                primary: (info.monitorInfo.dwFlags & 1) != 0, // MONITORINFOF_PRIMARY
                device_name: String::from_utf16_lossy(&info.szDevice[..len]),
            });
        }
        BOOL(1)
    }

    pub fn list_monitors() -> Vec<MonitorInfo> {
        let mut enum_entries: Vec<EnumEntry> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(collect_monitor),
                LPARAM((&mut enum_entries) as *mut Vec<EnumEntry> as isize),
            );
        }

        let mut monitors: Vec<MonitorInfo> = Vec::new();
        unsafe {
            let (mut num_paths, mut num_modes) = (0u32, 0u32);
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
                == ERROR_SUCCESS
            {
                let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
                let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];
                if QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut num_paths,
                    paths.as_mut_ptr(),
                    &mut num_modes,
                    modes.as_mut_ptr(),
                    None,
                ) == ERROR_SUCCESS
                {
                    for p in &paths[..num_paths as usize] {
                        let source_idx = p.sourceInfo.Anonymous.modeInfoIdx as usize;
                        let Some(source_mode) = modes.get(source_idx) else {
                            continue;
                        };
                        let sm = source_mode.Anonymous.sourceMode;
                        let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
                        target_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                            adapterId: p.targetInfo.adapterId,
                            id: p.targetInfo.id,
                        };
                        if DisplayConfigGetDeviceInfo(&mut target_name.header) != 0 {
                            continue;
                        }
                        let raw_name = &target_name.monitorFriendlyDeviceName;
                        let name_len = raw_name.iter().position(|&c| c == 0).unwrap_or(raw_name.len());
                        let friendly = String::from_utf16_lossy(&raw_name[..name_len]);
                        let rate = p.targetInfo.refreshRate;
                        let hz = if rate.Denominator > 0 {
                            (rate.Numerator as f64 / rate.Denominator as f64).round() as u32
                        } else {
                            60
                        };
                        let pos = sm.position;
                        let matched = enum_entries
                            .iter()
                            .find(|e| e.left == pos.x && e.top == pos.y);
                        let (width, height, primary) = match matched {
                            Some(e) => (e.width, e.height, e.primary),
                            None => (sm.width, sm.height, pos.x == 0 && pos.y == 0),
                        };
                        monitors.push(MonitorInfo {
                            id: format!(
                                "{:04x}-{:04x}-{}",
                                target_name.edidManufactureId,
                                target_name.edidProductCodeId,
                                p.targetInfo.id
                            ),
                            name: if friendly.is_empty() {
                                "Built-in display".to_owned()
                            } else {
                                friendly
                            },
                            width,
                            height,
                            refresh_hz: hz.max(1),
                            left: pos.x,
                            top: pos.y,
                            primary,
                        });
                    }
                }
            }
        }

        // Fallback if QueryDisplayConfig returned nothing (e.g., virtual/RDP display).
        if monitors.is_empty() {
            for (i, e) in enum_entries.into_iter().enumerate() {
                monitors.push(MonitorInfo {
                    id: format!("gdi-{i}"),
                    name: e.device_name,
                    width: e.width,
                    height: e.height,
                    refresh_hz: 60,
                    left: e.left,
                    top: e.top,
                    primary: e.primary,
                });
            }
        }

        disambiguate_names(&mut monitors);
        monitors
    }

    /// The monitor with exactly this id, or `None` while it is not connected.
    pub fn find_monitor_by_id(id: &str) -> Option<(HMONITOR, MonitorInfo)> {
        let m = list_monitors().into_iter().find(|m| m.id == id)?;
        let hm = unsafe { MonitorFromPoint(POINT { x: m.left, y: m.top }, MONITOR_DEFAULTTONULL) };
        (!hm.is_invalid()).then_some((hm, m))
    }

    pub fn find_monitor(wanted_id: &str) -> (HMONITOR, MonitorInfo) {
        let all = list_monitors();
        if !wanted_id.is_empty() {
            if let Some(m) = all.iter().find(|m| m.id == wanted_id).cloned() {
                let hm = unsafe { MonitorFromPoint(POINT { x: m.left, y: m.top }, MONITOR_DEFAULTTOPRIMARY) };
                return (hm, m);
            }
        }
        if let Some(primary) = all.iter().find(|m| m.primary).cloned() {
            let hm = unsafe {
                MonitorFromPoint(
                    POINT { x: primary.left, y: primary.top },
                    MONITOR_DEFAULTTOPRIMARY,
                )
            };
            return (hm, primary);
        }
        let hm = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let hz = unsafe {
            let dc = windows::Win32::Graphics::Gdi::GetDC(None);
            let r = GetDeviceCaps(Some(dc), VREFRESH);
            windows::Win32::Graphics::Gdi::ReleaseDC(None, dc);
            if r > 0 { r as u32 } else { 60 }
        };
        (
            hm,
            all.into_iter().next().unwrap_or(MonitorInfo {
                id: "primary".into(),
                name: "Primary display".into(),
                refresh_hz: hz,
                primary: true,
                ..Default::default()
            }),
        )
    }

    fn disambiguate_names(monitors: &mut [MonitorInfo]) {
        let names: Vec<String> = monitors.iter().map(|m| m.name.clone()).collect();
        for (i, m) in monitors.iter_mut().enumerate() {
            let total = names.iter().filter(|n| **n == names[i]).count();
            if total > 1 {
                let nth = names[..=i].iter().filter(|n| **n == names[i]).count();
                m.name = format!("{} ({nth})", names[i]);
            }
        }
    }
}

#[cfg(windows)]
pub use win::{find_monitor, find_monitor_by_id, list_monitors};

#[cfg(not(windows))]
pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}
