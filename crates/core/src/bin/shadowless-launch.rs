#![cfg_attr(windows, windows_subsystem = "windows")]

// The newest MSVC linker version among the shipped binaries that import the VC++ runtime.
// Keep equal to VcRuntimeMinimum in installer/Shadowless-0.4.iss; check_package.py enforces both.
#[cfg(any(windows, test))]
const VC_RUNTIME_MINIMUM: [u16; 3] = [14, 44, 0];

#[cfg(any(windows, test))]
fn runtime_version_supported(version: [u16; 3]) -> bool {
    version >= VC_RUNTIME_MINIMUM
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let raw_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(pos) = raw_args.iter().position(|a| a == "--apply-update") {
        let Some(plan_path) = raw_args.get(pos + 1) else {
            return std::process::ExitCode::FAILURE;
        };
        let elevated = raw_args.iter().any(|a| a == "--elevated");
        return match shadowless_update::windows_patch::apply_windows_update_plan(
            std::path::Path::new(plan_path),
            elevated,
            true,
        ) {
            Ok(_) => std::process::ExitCode::SUCCESS,
            Err(_) => std::process::ExitCode::FAILURE,
        };
    }
    if !vc_runtime::check() {
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(shadowless_core_proto::launcher::main(raw_args))
}

#[cfg(windows)]
mod vc_runtime {
    use super::{runtime_version_supported, VC_RUNTIME_MINIMUM};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::FreeLibrary,
        Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
        },
        System::{
            LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            SystemInformation::GetSystemDirectoryW,
        },
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, SW_SHOWNORMAL,
            },
        },
    };

    const REDIST_URL: &str = "https://aka.ms/vc14/vc_redist.x64.exe";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    pub(super) fn check() -> bool {
        let mut system_dir = [0; 260];
        // The API returns the character count without the terminating NUL on success.
        let len = unsafe { GetSystemDirectoryW(system_dir.as_mut_ptr(), system_dir.len() as u32) };
        if len > 0
            && (len as usize) < system_dir.len()
            && ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"]
                .iter()
                .all(|dll| {
                    let mut path = system_dir[..len as usize].to_vec();
                    path.push(b'\\' as u16);
                    path.extend(wide(dll));
                    system_dll_supported(&path)
                })
        {
            return true;
        }

        let [major, minor, build] = VC_RUNTIME_MINIMUM;
        let message = wide(&format!(
            "Shadowless requires the Microsoft Visual C++ Redistributable (x64) version \
             {major}.{minor}.{build} or later. Install it, then open Shadowless again.\n\n\
             Open the Microsoft download?"
        ));
        let title = wide("Shadowless");
        // All input pointers refer to NUL-terminated UTF-16 strings.
        unsafe {
            if MessageBoxW(
                null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) == IDYES
            {
                ShellExecuteW(
                    null_mut(),
                    wide("open").as_ptr(),
                    wide(REDIST_URL).as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        false
    }

    fn system_dll_supported(path: &[u16]) -> bool {
        // The full path and search flag restrict loading to the system directory.
        let module =
            unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return false;
        }
        let supported = file_version(path).is_some_and(runtime_version_supported);
        unsafe { FreeLibrary(module) };
        supported
    }

    fn file_version(path: &[u16]) -> Option<[u16; 3]> {
        // VerQueryValueW returns a pointer into the live version info buffer.
        unsafe {
            let size = GetFileVersionInfoSizeW(path.as_ptr(), null_mut());
            if size == 0 {
                return None;
            }
            let mut info = vec![0u32; (size as usize).div_ceil(4)];
            if GetFileVersionInfoW(path.as_ptr(), 0, size, info.as_mut_ptr().cast()) == 0 {
                return None;
            }
            let mut fixed = null_mut();
            let mut len = 0;
            if VerQueryValueW(
                info.as_ptr().cast(),
                wide("\\").as_ptr(),
                &mut fixed,
                &mut len,
            ) == 0
                || fixed.is_null()
                || (len as usize) < size_of::<VS_FIXEDFILEINFO>()
            {
                return None;
            }
            let fixed = fixed.cast::<VS_FIXEDFILEINFO>().read_unaligned();
            (fixed.dwSignature == 0xFEEF04BD).then_some([
                (fixed.dwFileVersionMS >> 16) as u16,
                fixed.dwFileVersionMS as u16,
                (fixed.dwFileVersionLS >> 16) as u16,
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_accepts_the_14_44_runtime_the_binaries_need() {
        assert!(runtime_version_supported([14, 44, 35211]));
        assert!(!runtime_version_supported([14, 43, u16::MAX]));
    }

    #[test]
    fn launcher_compares_runtime_versions_numerically() {
        let [major, minor, build] = VC_RUNTIME_MINIMUM;
        assert!(runtime_version_supported(VC_RUNTIME_MINIMUM));
        assert!(runtime_version_supported([major, minor, build + 1]));
        assert!(runtime_version_supported([major, minor + 1, 0]));
        assert!(runtime_version_supported([major + 1, 0, 0]));
        assert!(!runtime_version_supported([major, minor - 1, u16::MAX]));
        assert!(!runtime_version_supported([major - 1, u16::MAX, u16::MAX]));
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("Use shadowless-core-proto launch on this platform.");
    std::process::ExitCode::FAILURE
}
