//! Keeps capture on time next to a game that uses the whole PC.

use windows::core::{w, Interface};
use windows::Wdk::Graphics::Direct3D::{D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread,
    SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

/// Registers the current thread with the multimedia scheduler until it is dropped (on the same thread).
pub struct CaptureThread(Option<HANDLE>);

impl CaptureThread {
    pub fn start() -> Self {
        let mut task = 0;
        unsafe {
            // Stays in effect where the multimedia scheduler service is turned off.
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            Self(AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task).ok())
        }
    }

    pub fn registered(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

/// Lets the small copy and colour conversion of each frame go ahead of a game's queued work. Without it, a game that
/// keeps the GPU at 100 % delays them so much that the encoder takes only some of the frames. Returns what Windows
/// accepted, for the log.
pub fn raise_gpu_priority(device: &ID3D11Device) -> String {
    let thread = device.cast::<IDXGIDevice>().and_then(|device| unsafe { device.SetGPUThreadPriority(7) });
    // Of this process, which only captures: the window and the overlay are others.
    let process = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH) };
    let text = |error: Option<i32>| error.map_or("raised".to_owned(), |code| format!("refused {code:#010x}"));
    format!("gpu_thread={} gpu_process={}", text(thread.err().map(|e| e.code().0)), text(process.is_err().then_some(process.0)))
}
