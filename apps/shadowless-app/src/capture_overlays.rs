use crate::{dialogs, worker::Command, MainWindow};
use image::{AnimationDecoder, ImageDecoder};
use shadowless_client::{OverlayLayer, OverlayScene};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::BufReader,
    path::Path,
    sync::mpsc::SyncSender,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
struct Editor {
    draft: OverlayScene,
    previews: HashMap<String, Preview>,
}

struct Preview {
    image: Image,
    gif: Option<image::Frames<'static>>,
    next: Instant,
}

thread_local! {
    static EDITOR: RefCell<Editor> = RefCell::new(Editor::default());
    static CLOCK: Timer = Timer::default();
}

pub(crate) fn bind(window: &MainWindow, actions: SyncSender<Command>) {
    let weak = window.as_weak();
    window.on_capture_overlays_page(move |shown| {
        let Some(window) = weak.upgrade() else { return };
        if shown {
            refresh(&window);
            let weak = weak.clone();
            CLOCK.with(|timer| timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
                if let Some(window) = weak.upgrade().filter(|w| w.window().is_visible()) {
                    animate(&window);
                }
            }));
        } else {
            CLOCK.with(Timer::stop);
            EDITOR.with(|editor| editor.borrow_mut().previews.clear());
        }
    });

    let weak = window.as_weak();
    window.on_capture_overlay_add(move || {
        let Some(window) = weak.upgrade() else { return };
        dialogs::pick_media(&window, |window, result| match result {
            Ok(Some(path)) => add(window, path),
            Ok(None) => {},
            Err(error) => window.set_capture_overlay_status(error.into()),
        });
    });

    let weak = window.as_weak();
    let enable_actions = actions.clone();
    window.on_capture_overlays_enable(move |on| {
        if let Some(window) = weak.upgrade() {
            if !editable(&window) {
                return;
            }
            let scene = EDITOR.with(|editor| {
                let mut e = editor.borrow_mut();
                e.draft.enabled = on;
                e.draft.clone()
            });
            window.set_capture_overlays_enabled(on);
            match enable_actions.try_send(Command::CaptureOverlays(scene)) {
                Ok(()) => {
                    window.set_action_pending(true);
                    window.set_capture_overlay_status(crate::localize(
                        &window,
                        if on { "Enabling capture overlays…" } else { "Disabling capture overlays…" },
                    ));
                }
                Err(_) => window.set_capture_overlay_status(crate::localize(
                    &window,
                    "Could not send capture overlays to Core.",
                )),
            }
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlay_remove(move |index| {
        if let Some(window) = weak.upgrade() {
            edit(&window, |editor| {
                if (index as usize) < editor.draft.layers.len() {
                    editor.draft.layers.remove(index as usize);
                    window.set_capture_overlay_selected(index.min(editor.draft.layers.len() as i32 - 1));
                }
            });
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlay_move(move |index, direction| {
        if let Some(window) = weak.upgrade() {
            edit(&window, |editor| {
                let destination = index + direction;
                let count = editor.draft.layers.len();
                if (index as usize) < count && (destination as usize) < count {
                    editor.draft.layers.swap(index as usize, destination as usize);
                    window.set_capture_overlay_selected(destination);
                }
            });
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlay_visible(move |index, on| {
        if let Some(window) = weak.upgrade() {
            edit_layer(&window, index, |layer| layer.enabled = on);
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlay_position(move |index, x, y| {
        if let Some(window) = weak.upgrade() {
            edit_layer(&window, index, |layer| {
                layer.x = f64::from(x) / 100.0;
                layer.y = f64::from(y) / 100.0;
            });
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlay_edit(move |index, key, percent| {
        if let Some(window) = weak.upgrade() {
            let fraction = f64::from(percent) / 100.0;
            edit_layer(&window, index, |layer| match key.as_str() {
                "x" => layer.x = fraction,
                "y" => layer.y = fraction,
                "width" => layer.width = fraction,
                "height" => layer.height = fraction,
                "opacity" => layer.opacity = percent.round() as i32,
                _ => {},
            });
        }
    });
    let weak = window.as_weak();
    window.on_capture_overlays_apply(move || {
        let Some(window) = weak.upgrade().filter(|w| editable(w)) else { return };
        let scene = EDITOR.with(|editor| editor.borrow().draft.clone());
        match actions.try_send(Command::CaptureOverlays(scene)) {
            Ok(()) => {
                window.set_action_pending(true);
                window.set_capture_overlay_status(crate::localize(&window, "Saving capture overlays…"));
            }
            Err(_) => window.set_capture_overlay_status(crate::localize(&window, "Could not send capture overlays to Core.")),
        }
    });
}

pub(crate) fn load(window: &MainWindow, scene: OverlayScene) {
    EDITOR.with(|editor| *editor.borrow_mut() = Editor { draft: scene, ..Editor::default() });
    window.set_capture_overlays_ready(true);
    window.set_capture_overlay_selected(-1);
    window.set_capture_overlay_status("".into());
    if window.get_page() == "overlays" { refresh(window); }
}

pub(crate) fn saved(window: &MainWindow, result: Result<Option<String>, String>) {
    let text = match result {
        Ok(None) => crate::localize(window, "Capture overlays saved."),
        Ok(Some(warning)) => warning.into(),
        Err(error) => error.into(),
    };
    window.set_capture_overlay_status(text);
}

fn editable(window: &MainWindow) -> bool {
    window.get_capture_overlays_ready() && !window.get_action_pending() && window.get_connection() == "Connected"
}

fn edit(window: &MainWindow, mutate: impl FnOnce(&mut Editor)) {
    if !editable(window) { return; }
    EDITOR.with(|editor| {
        let mut editor = editor.borrow_mut();
        mutate(&mut editor);
        editor.draft.normalize().expect("editor creates a valid overlay scene");
    });
    refresh(window);
    window.set_capture_overlay_status(crate::localize(window, "Apply to save capture overlays."));
}

fn edit_layer(window: &MainWindow, index: i32, mutate: impl FnOnce(&mut OverlayLayer)) {
    edit(window, |editor| {
        if let Some(layer) = editor.draft.layers.get_mut(index as usize) {
            mutate(layer);
        }
    });
}

fn add(window: &MainWindow, path: String) {
    if !editable(window) || window.get_page() != "overlays" { return; }
    if !OverlayLayer::supports(&path) || !Path::new(&path).is_file() {
        window.set_capture_overlay_status(crate::localize(window, "Choose a supported local image or GIF."));
        return;
    }
    let Some(preview) = Preview::open(&path) else {
        window.set_capture_overlay_status(crate::localize(window, "Could not read the overlay image."));
        return;
    };
    edit(window, |editor| {
        if editor.draft.layers.len() >= OverlayScene::MAX_LAYERS { return; }
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let mut id = time.to_string();
        while editor.draft.layers.iter().any(|layer| layer.id == id) { id.push('0'); }
        if editor.draft.layers.is_empty() { editor.draft.enabled = true; }
        editor.previews.insert(path.clone(), preview);
        editor.draft.layers.insert(0, OverlayLayer {
            id, path, enabled: true, x: 0.7, y: 0.7, width: 0.25, height: 0.25, opacity: 100,
        });
        window.set_capture_overlay_selected(0);
    });
}

fn refresh(window: &MainWindow) {
    EDITOR.with(|editor| {
        let mut editor = editor.borrow_mut();
        let Editor { draft, previews } = &mut *editor;
        previews.retain(|path, _| draft.layers.iter().any(|layer| &layer.path == path));
        let rows: Vec<_> = draft.layers.iter().map(|layer| {
            let path = Path::new(&layer.path);
            let missing = !path.is_file();
            let preview = previews.entry(layer.path.clone())
                .or_insert_with(|| Preview::open(&layer.path).unwrap_or_else(Preview::empty));
            crate::OverlayLayer {
                name: path.file_name().and_then(|name| name.to_str()).unwrap_or(&layer.path).into(),
                visible: layer.enabled, missing,
                x: (layer.x * 100.0) as f32, y: (layer.y * 100.0) as f32,
                width: (layer.width * 100.0) as f32, height: (layer.height * 100.0) as f32,
                opacity: layer.opacity as f32, preview: preview.image.clone(),
            }
        }).collect();
        window.set_capture_overlays_enabled(draft.enabled);
        window.set_capture_overlay_layers(ModelRc::new(VecModel::from(rows)));
    });
}

fn animate(window: &MainWindow) {
    let now = Instant::now();
    let model = window.get_capture_overlay_layers();
    EDITOR.with(|editor| {
        let mut editor = editor.borrow_mut();
        let Editor { draft, previews } = &mut *editor;
        if !draft.enabled { return; }
        for (path, preview) in previews.iter_mut() {
            if preview.gif.is_none() || preview.next > now { continue; }
            preview.advance(path, now);
            for (index, layer) in draft.layers.iter().enumerate() {
                if layer.path == *path {
                    if let Some(mut row) = model.row_data(index) {
                        row.preview = preview.image.clone();
                        model.set_row_data(index, row);
                    }
                }
            }
        }
    });
}

impl Preview {
    fn empty() -> Self {
        Self { image: Image::default(), gif: None, next: Instant::now() }
    }

    fn open(path: &str) -> Option<Self> {
        if !Path::new(path).is_file() { return None; }
        let mut preview = Self::empty();
        if path.to_ascii_lowercase().ends_with(".gif") {
            preview.gif = Some(gif_frames(path)?);
            preview.advance(path, Instant::now());
        } else {
            let mut reader = image::ImageReader::open(path).ok()?;
            reader.limits(preview_limits());
            preview.image = preview_image(reader.decode().ok()?.into_rgba8());
        }
        (preview.image.size().width > 0).then_some(preview)
    }

    fn advance(&mut self, path: &str, now: Instant) {
        let mut frame = self.gif.as_mut().and_then(Iterator::next);
        if frame.is_none() {
            self.gif = gif_frames(path);
            frame = self.gif.as_mut().and_then(Iterator::next);
        }
        if let Some(Ok(frame)) = frame {
            let delay = Duration::from(frame.delay()).max(Duration::from_millis(10));
            self.image = preview_image(frame.into_buffer());
            self.next = (self.next + delay).max(now);
        } else {
            self.gif = None;
        }
    }
}

fn preview_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 * 1024 * 1024);
    limits
}

fn gif_frames(path: &str) -> Option<image::Frames<'static>> {
    let mut decoder = image::codecs::gif::GifDecoder::new(BufReader::new(File::open(path).ok()?)).ok()?;
    decoder.set_limits(preview_limits()).ok()?;
    Some(decoder.into_frames())
}

fn preview_image(pixels: image::RgbaImage) -> Image {
    let pixels = if pixels.width() > 512 || pixels.height() > 512 {
        image::DynamicImage::ImageRgba8(pixels).thumbnail(512, 512).into_rgba8()
    } else { pixels };
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        pixels.as_raw(), pixels.width(), pixels.height(),
    ))
}

#[cfg(windows)]
pub(crate) fn pick_windows_file(pick: crate::dialogs::Pick) -> Result<Option<String>, String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let text = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
    let mut name = vec![0u16; 32768];
    let filter = text(&format!("{}\0{}\0", pick.kind(), pick.extensions().replace(' ', ";")));
    let title = text(pick.title());
    let mut picker = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFile: name.as_mut_ptr(), nMaxFile: name.len() as u32,
        lpstrTitle: title.as_ptr(), lpstrFilter: filter.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut picker) } != 0 {
        let end = name.iter().position(|&character| character == 0).unwrap_or(name.len());
        return String::from_utf16(&name[..end]).map(Some).map_err(|error| error.to_string());
    }
    if unsafe { CommDlgExtendedError() } == 0 { Ok(None) } else { Err("Could not open the system file chooser.".into()) }
}

#[cfg(windows)]
pub(crate) fn pick_windows_folder(start: &str) -> Result<Option<String>, String> {
    if let Ok(result) = pick_windows_folder_modern(start) {
        return Ok(result);
    }
    pick_windows_folder_legacy()
}

#[cfg(windows)]
fn pick_windows_folder_modern(start: &str) -> Result<Option<String>, ()> {
    use std::ffi::c_void;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{HWND, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::Shell::{
        SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    const CLSID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
    const IID_IFILE_DIALOG: GUID = GUID::from_u128(0x42f85136_db7e_439c_85f1_e4075d135fc8);
    const IID_ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
    const HRESULT_CANCELLED: i32 = 0x8007_04C7u32 as i32;

    unsafe fn vtable_fn(obj: *mut c_void, index: usize) -> *const c_void {
        let vt = *(obj as *const *const *const c_void);
        *vt.add(index)
    }
    unsafe fn release(obj: *mut c_void) {
        if !obj.is_null() {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(vtable_fn(obj, 2));
            let _ = f(obj);
        }
    }

    unsafe {
        let hr = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let should_uninit = hr == S_OK || hr == S_FALSE;
        // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread.
        if hr < 0 && hr != 0x8001_0106u32 as i32 {
            return Err(());
        }

        let mut dialog: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_DIALOG,
            &mut dialog,
        );
        if hr < 0 || dialog.is_null() {
            if should_uninit { CoUninitialize(); }
            return Err(());
        }

        let outcome = (|| -> Result<Option<String>, ()> {
            let get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
                std::mem::transmute(vtable_fn(dialog, 10));
            let set_options: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(vtable_fn(dialog, 9));
            let mut opts = 0u32;
            if get_options(dialog, &mut opts) < 0 {
                return Err(());
            }
            if set_options(dialog, opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM) < 0 {
                return Err(());
            }

            let title: Vec<u16> = "Shadowless: choose a folder\0".encode_utf16().collect();
            let set_title: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
                std::mem::transmute(vtable_fn(dialog, 17));
            let _ = set_title(dialog, title.as_ptr());

            let clean_start = start.trim_end_matches(['/', '\\']).replace('/', "\\");
            if !clean_start.is_empty() && std::path::Path::new(&clean_start).is_dir() {
                let mut wide_start: Vec<u16> = clean_start.encode_utf16().collect();
                wide_start.push(0);
                let mut folder_item: *mut c_void = std::ptr::null_mut();
                if SHCreateItemFromParsingName(
                    wide_start.as_ptr(),
                    std::ptr::null_mut(),
                    &IID_ISHELL_ITEM,
                    &mut folder_item,
                ) >= 0 && !folder_item.is_null() {
                    let set_folder: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 =
                        std::mem::transmute(vtable_fn(dialog, 12));
                    let _ = set_folder(dialog, folder_item);
                    release(folder_item);
                }
            }

            let show: unsafe extern "system" fn(*mut c_void, HWND) -> i32 =
                std::mem::transmute(vtable_fn(dialog, 3));
            let hr = show(dialog, std::ptr::null_mut());
            if hr == HRESULT_CANCELLED {
                return Ok(None);
            }
            if hr < 0 {
                return Err(());
            }

            let get_result: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(vtable_fn(dialog, 20));
            let mut item: *mut c_void = std::ptr::null_mut();
            if get_result(dialog, &mut item) < 0 || item.is_null() {
                return Err(());
            }

            let get_display_name: unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> i32 =
                std::mem::transmute(vtable_fn(item, 5));
            let mut raw_path: *mut u16 = std::ptr::null_mut();
            let hr = get_display_name(item, SIGDN_FILESYSPATH, &mut raw_path);
            release(item);
            if hr < 0 || raw_path.is_null() {
                return Err(());
            }
            let mut len = 0usize;
            while *raw_path.add(len) != 0 {
                len += 1;
            }
            let path = String::from_utf16(std::slice::from_raw_parts(raw_path, len)).map_err(|_| ());
            CoTaskMemFree(raw_path as *const c_void);
            path.map(Some)
        })();

        release(dialog);
        if should_uninit { CoUninitialize(); }
        outcome
    }
}

#[cfg(windows)]
fn pick_windows_folder_legacy() -> Result<Option<String>, String> {
    use windows_sys::Win32::UI::Shell::{
        BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, ILFree, SHBrowseForFolderW,
        SHGetPathFromIDListW,
    };
    let title: Vec<u16> = "Shadowless: choose a folder\0".encode_utf16().collect();
    let mut display = [0u16; 260];
    let info = BROWSEINFOW {
        hwndOwner: std::ptr::null_mut(),
        pidlRoot: std::ptr::null_mut(),
        pszDisplayName: display.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: None,
        lParam: 0,
        iImage: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&info) };
    if pidl.is_null() {
        return Ok(None);
    }
    let mut path = [0u16; 32768];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
    unsafe { ILFree(pidl) };
    if ok == 0 {
        return Err("Could not resolve the selected folder path.".into());
    }
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    String::from_utf16(&path[..end]).map(Some).map_err(|e| e.to_string())
}
