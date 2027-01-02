//! Zero-copy GPU color conversion (`ID3D11VideoProcessor`: BGRA -> NV12) and multi-vendor
//! Media Foundation hardware encoding (NVIDIA, AMD, Intel) with software MFT fallback.
//!
//! Certain Media Foundation / DXGI allocator patterns adapted from `kleo6647/Crust` (MIT).

use crate::mux::set_video_attributes;
use crate::ring::VideoPacket;
use crate::{VideoCodec, SECOND};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::core::{Error, Interface, Result, GUID};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

/// Converted frames that can wait for the encoder. Under a game that fills the GPU, conversions finish late and several
/// at once: a short queue turns that into a delay, which a replay does not notice, instead of missing frames.
const MAX_QUEUE: usize = 24;
/// Textures beyond the queue: the kept sample and those inside the encoder.
const SPARE: usize = 8;
const MAX_CACHED_VIEWS: usize = MAX_QUEUE + SPARE;

/// At most about 100 MB of video memory, and never so short that it stops helping.
fn queue_len(width: u32, height: u32) -> usize {
    (100_000_000 / (width as usize * height as usize * 3 / 2).max(1)).clamp(8, MAX_QUEUE)
}
const KEPT_SAMPLE_KEY: GUID = GUID::from_u128(0x7c4e91a2_3b60_4e1f_9d22_8a5f1e7b0c14);

pub struct GpuConverter {
    video_ctx: ID3D11VideoContext1,
    video_dev: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_view: Option<ID3D11VideoProcessorInputView>,
    inputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    outputs: RefCell<Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorOutputView)>>,
}

impl GpuConverter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
    ) -> Result<Self> {
        unsafe {
            let video_dev: ID3D11VideoDevice = device.cast()?;
            let video_ctx: ID3D11VideoContext1 = context.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            };
            let enumerator = video_dev.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: rate,
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            })?;
            let processor = video_dev.CreateVideoProcessor(&enumerator, 0)?;
            video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let (shape_w, shape_h) = canvas(src_w, src_h);
            let area = fit_rect(shape_w, shape_h, dst_w, dst_h);
            video_ctx.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&area));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            video_ctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            video_ctx.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            video_ctx.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            Ok(Self {
                video_ctx,
                video_dev,
                enumerator,
                processor,
                input_view: None,
                inputs: Vec::new(),
                outputs: RefCell::default(),
            })
        }
    }

    pub fn set_input(&mut self, tex: &ID3D11Texture2D) -> Result<()> {
        if let Some((_, view)) = self.inputs.iter().find(|(t, _)| t == tex) {
            self.input_view = Some(view.clone());
            return Ok(());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view = None;
        unsafe {
            self.video_dev
                .CreateVideoProcessorInputView(tex, &self.enumerator, &desc, Some(&mut view))?
        };
        if self.inputs.len() >= MAX_CACHED_VIEWS {
            self.inputs.clear();
        }
        if let Some(v) = &view {
            self.inputs.push((tex.clone(), v.clone()));
        }
        self.input_view = view;
        Ok(())
    }

    pub fn has_input(&self) -> bool {
        self.input_view.is_some()
    }

    fn output_view(&self, tex: &ID3D11Texture2D, slice: u32) -> Result<ID3D11VideoProcessorOutputView> {
        let mut outputs = self.outputs.borrow_mut();
        if let Some((_, _, view)) = outputs.iter().find(|(t, s, _)| t == tex && *s == slice) {
            return Ok(view.clone());
        }
        let mut desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if slice > 0 {
            desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_VPOV {
                MipSlice: 0,
                FirstArraySlice: slice,
                ArraySize: 1,
            };
        }
        let mut view = None;
        unsafe {
            self.video_dev
                .CreateVideoProcessorOutputView(tex, &self.enumerator, &desc, Some(&mut view))?
        };
        let view = view.unwrap();
        if outputs.len() >= MAX_CACHED_VIEWS {
            outputs.clear();
        }
        outputs.push((tex.clone(), slice, view.clone()));
        Ok(view)
    }

    pub fn convert(&self, dst_tex: &ID3D11Texture2D, slice: u32) -> Result<()> {
        let out_view = self.output_view(dst_tex, slice)?;
        unsafe {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(self.input_view.clone()),
                ..Default::default()
            };
            let res = self.video_ctx.VideoProcessorBlt(
                &self.processor,
                &out_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            res
        }
    }
}

/// The shape a source is shown in: 4:3, 5:4, 16:10 and the like are stretched to 16:9, as a monitor does with
/// a stretched game. Wider ones, and portrait monitors, keep their own.
fn canvas(width: u32, height: u32) -> (u32, u32) {
    if height <= width && width * 9 < height * 16 {
        ((height * 16 / 9 + 1) & !1, height & !1)
    } else {
        (width & !1, height & !1)
    }
}

/// The size to encode a source at: its shape (see `canvas`), made smaller to fit `max` but never larger.
/// On a portrait monitor `max` is turned too. H.264 encoders stop at 4096 pixels a side.
pub fn output_size(width: u32, height: u32, codec: VideoCodec, max: Option<(u32, u32)>) -> (u32, u32) {
    let (w, h) = canvas(width, height);
    let limit = if codec == VideoCodec::Hevc { 8192 } else { 4096 };
    let (long, short) = max.map_or((limit, limit), |(a, b)| (a.max(b).min(limit), a.min(b).min(limit)));
    let (max_w, max_h) = if h > w { (short, long) } else { (long, short) };
    if w <= max_w && h <= max_h {
        return (w, h);
    }
    let even = |side: u32, to: u32, from: u32| ((side * to + from) / (2 * from) * 2).max(2);
    if w * max_h >= h * max_w {
        (max_w, even(h, max_w, w))
    } else {
        (even(w, max_h, h), max_h)
    }
}

/// The largest centred area with the shape of the source. A bar under 1 % is only rounding, so it is filled.
fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> RECT {
    let fill = |size: u32, whole: u32| if size * 100 >= whole * 99 { whole } else { size & !1 };
    let w = fill((dst_h * src_w / src_h.max(1)).min(dst_w), dst_w);
    let h = fill((dst_w * src_h / src_w.max(1)).min(dst_h), dst_h);
    let left = ((dst_w - w) / 2 & !1) as i32;
    let top = ((dst_h - h) / 2 & !1) as i32;
    RECT {
        left,
        top,
        right: left + w as i32,
        bottom: top + h as i32,
    }
}

pub struct EncoderSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: VideoCodec,
}

pub struct VideoEncoder {
    activate: IMFActivate,
    transform: IMFTransform,
    kind: EncoderKind,
    frame_duration: i64,
    max_queue: usize,
    /// What `pump` found, for the next `poll`.
    ready: Vec<VideoPacket>,
    failed: Option<Error>,
    pub hevc: bool,
    pub hardware: bool,
    pub name: String,
    pub bitrate_bps: u32,
}

enum EncoderKind {
    Hardware {
        events: IMFMediaEventGenerator,
        allocator: IMFVideoSampleAllocatorEx,
        wanted: u32,
        /// Converted, with their time set, oldest first.
        queue: VecDeque<IMFSample>,
        last_sample: Option<IMFSample>,
    },
    Software(SoftwareState),
}

struct SoftwareState {
    context: ID3D11DeviceContext,
    target: ID3D11Texture2D,
    staging: [ID3D11Texture2D; 2],
    times: [Option<i64>; 2],
    turn: usize,
    width: usize,
    height: usize,
    output_size: u32,
    done: Vec<VideoPacket>,
}

fn enum_mfts(hardware: bool, hevc: bool) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if hevc {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        },
    };
    let kind = if hardware {
        MFT_ENUM_FLAG_HARDWARE
    } else {
        MFT_ENUM_FLAG_SYNCMFT
    };
    let (mut found, mut count) = (std::ptr::null_mut(), 0u32);
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            kind | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut found,
            &mut count,
        )?;
        let list = (0..count as usize)
            .filter_map(|i| std::ptr::read(found.add(i)))
            .collect();
        CoTaskMemFree(Some(found as _));
        Ok(list)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut ptr = windows::core::PWSTR::null();
        let mut len = 0u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
            .is_ok()
            && !ptr.is_null()
        {
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr.0, len as usize));
            CoTaskMemFree(Some(ptr.0 as _));
            return s;
        }
    }
    "Media Foundation Encoder".to_owned()
}

impl VideoEncoder {
    pub fn new(device: &ID3D11Device, settings: EncoderSettings) -> Result<Self> {
        let mut last_err = Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "No video encoder found");
        let candidates: &[(bool, bool)] = match settings.codec {
            VideoCodec::Hevc => &[(true, true), (true, false), (false, false)],
            VideoCodec::H264 => &[(true, false), (false, false)],
        };
        for &(hardware, hevc) in candidates {
            let Ok(list) = enum_mfts(hardware, hevc) else {
                continue;
            };
            for act in list {
                let name = friendly_name(&act);
                match Self::open(&act, hardware, hevc, name, device, &settings) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        let _ = unsafe { act.ShutdownObject() };
                        last_err = e;
                    }
                }
            }
        }
        Err(last_err)
    }

    fn open(
        activate: &IMFActivate,
        hardware: bool,
        hevc: bool,
        name: String,
        device: &ID3D11Device,
        settings: &EncoderSettings,
    ) -> Result<Self> {
        let bitrate = if hevc && settings.codec == VideoCodec::H264 {
            settings.bitrate_bps * 2 / 3
        } else {
            settings.bitrate_bps
        };
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let (mut token, mut manager) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(device, token)?;

            if hardware {
                transform
                    .GetAttributes()?
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }

            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                let set = |k: &GUID, v: VARIANT| {
                    let _ = codec.SetValue(k, &v);
                };
                set(
                    &CODECAPI_AVEncCommonRateControlMode,
                    (eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32).into(),
                );
                set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
                set(&CODECAPI_AVEncCommonMaxBitRate, bitrate.into());
                // Short 1-second GOP for accurate replay trimming.
                set(&CODECAPI_AVEncMPVGOPSize, settings.fps.max(1).into());
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
                set(&CODECAPI_AVLowLatencyMode, hardware.into());
                if !hardware {
                    set(&CODECAPI_AVEncCommonQualityVsSpeed, 0u32.into());
                    set(&CODECAPI_AVEncNumWorkerThreads, 4u32.into());
                }
            }

            let out_type = MFCreateMediaType()?;
            set_video_attributes(&out_type, settings.width, settings.height, settings.fps)?;
            out_type.SetGUID(
                &MF_MT_SUBTYPE,
                if hevc {
                    &MFVideoFormat_HEVC
                } else {
                    &MFVideoFormat_H264
                },
            )?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            let profile = if hevc {
                eAVEncH265VProfile_Main_420_8.0
            } else {
                eAVEncH264VProfile_High.0
            };
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            transform.SetOutputType(0, &out_type, 0)?;

            let in_type = MFCreateMediaType()?;
            set_video_attributes(&in_type, settings.width, settings.height, settings.fps)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            transform.SetInputType(0, &in_type, 0)?;

            let kind = if hardware {
                let mut raw = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
                allocator.SetDirectXManager(&manager)?;
                let mut attrs = None;
                MFCreateAttributes(&mut attrs, 1)?;
                let attrs = attrs.unwrap();
                attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
                allocator.InitializeSampleAllocatorEx(2, (queue_len(settings.width, settings.height) + SPARE) as u32, &attrs, &in_type)?;
                EncoderKind::Hardware {
                    events: transform.cast()?,
                    allocator,
                    wanted: 0,
                    queue: VecDeque::new(),
                    last_sample: None,
                }
            } else {
                EncoderKind::Software(SoftwareState::new(
                    device,
                    &transform,
                    settings.width,
                    settings.height,
                )?)
            };

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                activate: activate.clone(),
                transform,
                kind,
                frame_duration: SECOND / settings.fps.max(1) as i64,
                max_queue: queue_len(settings.width, settings.height),
                ready: Vec::new(),
                failed: None,
                hevc,
                hardware,
                name,
                bitrate_bps: bitrate,
            })
        }
    }

    /// Everything encoded since the last call.
    pub fn poll(&mut self, on_packet: impl FnMut(VideoPacket)) -> Result<()> {
        self.pump();
        self.ready.drain(..).for_each(on_packet);
        self.failed.take().map_or(Ok(()), Err)
    }

    /// Takes finished packets and feeds the queue, between two calls to `poll`.
    pub fn pump(&mut self) {
        if self.failed.is_none() {
            self.failed = self.exchange().err();
        }
    }

    #[allow(non_upper_case_globals)]
    fn exchange(&mut self) -> Result<()> {
        let ready = &mut self.ready;
        let (events, wanted, queue) = match &mut self.kind {
            EncoderKind::Hardware { events, wanted, queue, .. } => (events, wanted, queue),
            EncoderKind::Software(sw) => {
                ready.append(&mut sw.done);
                return Ok(());
            }
        };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return feed(&self.transform, wanted, queue),
                Err(e) => return Err(e),
            };
            unsafe {
                event.GetStatus()?.ok()?;
                match MF_EVENT_TYPE(event.GetType()? as i32) {
                    METransformNeedInput => *wanted += 1,
                    METransformHaveOutput => {
                        if let Some(pkt) = take_output(&self.transform, None)? {
                            ready.push(pkt);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Frames are waiting for the encoder: `pump` again soon.
    pub fn has_queue(&self) -> bool {
        matches!(&self.kind, EncoderKind::Hardware { queue, .. } if !queue.is_empty())
    }

    /// Queues the converter's picture. `false`: the encoder is so far behind that there is no room.
    pub fn encode(&mut self, converter: &GpuConverter, is_new: bool, pts: i64) -> Result<bool> {
        let (allocator, wanted, queue, last_sample) = match &mut self.kind {
            EncoderKind::Hardware {
                allocator,
                wanted,
                queue,
                last_sample,
                ..
            } => (allocator, wanted, queue, last_sample),
            EncoderKind::Software(sw) => {
                sw.encode(&self.transform, converter, is_new, pts, self.frame_duration)?;
                return Ok(true);
            }
        };
        if queue.len() >= self.max_queue {
            return Ok(false);
        }
        unsafe {
            let sample = if let (false, Some(last)) = (is_new, &*last_sample) {
                let copy = MFCreateSample()?;
                copy.AddBuffer(&last.GetBufferByIndex(0)?)?;
                copy.SetUnknown(&KEPT_SAMPLE_KEY, last)?;
                copy
            } else {
                let sample = match allocator.AllocateSample() {
                    Ok(s) => s,
                    Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(false),
                    Err(e) => return Err(e),
                };
                let dxgi_buf: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
                let mut raw = std::ptr::null_mut();
                dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                let tex = ID3D11Texture2D::from_raw(raw);
                converter.convert(&tex, dxgi_buf.GetSubresourceIndex()?)?;
                *last_sample = Some(sample.clone());
                sample
            };
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(self.frame_duration)?;
            queue.push_back(sample);
        }
        feed(&self.transform, wanted, queue)?;
        Ok(true)
    }

    #[allow(non_upper_case_globals)]
    fn drain(&self) {
        let EncoderKind::Hardware { events, .. } = &self.kind else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        unsafe {
            // A lost device never reports the end of the drain.
            if self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).is_err() {
                return;
            }
            while Instant::now() < deadline {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(ev) => match MF_EVENT_TYPE(ev.GetType().unwrap_or(0) as i32) {
                        METransformDrainComplete => return,
                        METransformHaveOutput => {
                            let _ = take_output(&self.transform, None);
                        }
                        _ => {}
                    },
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => return,
                }
            }
        }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            self.drain();
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl SoftwareState {
    fn new(
        device: &ID3D11Device,
        transform: &IMFTransform,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let make = |usage, bind: i32, access: i32| -> Result<ID3D11Texture2D> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind as u32,
                CPUAccessFlags: access as u32,
                ..Default::default()
            };
            let mut tex = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
            Ok(tex.unwrap())
        };
        Ok(Self {
            context: unsafe { device.GetImmediateContext()? },
            target: make(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0, 0)?,
            staging: [
                make(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0)?,
                make(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0)?,
            ],
            times: [None; 2],
            turn: 0,
            width: width as usize,
            height: height as usize,
            output_size: unsafe { transform.GetOutputStreamInfo(0)? }
                .cbSize
                .max(width * height * 3 / 2),
            done: Vec::new(),
        })
    }

    fn encode(
        &mut self,
        transform: &IMFTransform,
        converter: &GpuConverter,
        is_new: bool,
        pts: i64,
        dur: i64,
    ) -> Result<()> {
        if is_new {
            converter.convert(&self.target, 0)?;
        }
        unsafe {
            self.context
                .CopyResource(&self.staging[self.turn], &self.target);
        }
        self.times[self.turn] = Some(pts);
        self.turn ^= 1;
        let Some(read_pts) = self.times[self.turn].take() else {
            return Ok(());
        };
        unsafe {
            let sample = MFCreateSample()?;
            let rows = self.height * 3 / 2;
            let size = self.width * rows;
            let buf = MFCreateMemoryBuffer(size as u32)?;
            let mut dst = std::ptr::null_mut();
            buf.Lock(&mut dst, None, None)?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging[self.turn], 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for r in 0..rows {
                let src = (mapped.pData as *const u8).add(r * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, dst.add(r * self.width), self.width);
            }
            self.context.Unmap(&self.staging[self.turn], 0);
            buf.Unlock()?;
            buf.SetCurrentLength(size as u32)?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(read_pts)?;
            sample.SetSampleDuration(dur)?;
            transform.ProcessInput(0, &sample, 0)?;
        }
        while let Some(pkt) = take_output(transform, Some(self.output_size))? {
            self.done.push(pkt);
        }
        Ok(())
    }
}

/// Hands over as many queued frames as the encoder has asked for.
fn feed(transform: &IMFTransform, wanted: &mut u32, queue: &mut VecDeque<IMFSample>) -> Result<()> {
    while *wanted > 0 {
        let Some(sample) = queue.pop_front() else { break };
        unsafe { transform.ProcessInput(0, &sample, 0)? };
        *wanted -= 1;
    }
    Ok(())
}

fn take_output(transform: &IMFTransform, alloc_size: Option<u32>) -> Result<Option<VideoPacket>> {
    unsafe {
        let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
        if let Some(size) = alloc_size {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
            out[0].pSample = ManuallyDrop::new(Some(sample));
        }
        let mut status = 0u32;
        let res = transform.ProcessOutput(0, &mut out, &mut status);
        let sample = ManuallyDrop::take(&mut out[0].pSample);
        ManuallyDrop::drop(&mut out[0].pEvents);
        match res {
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                transform.SetOutputType(0, &transform.GetOutputAvailableType(0, 0)?, 0)?;
                return Ok(None);
            }
            other => other?,
        }
        let Some(sample) = sample else {
            return Ok(None);
        };
        let buf = sample.ConvertToContiguousBuffer()?;
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let pts = sample.GetSampleTime()?;
        let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let data = std::slice::from_raw_parts(ptr, len as usize).into();
        buf.Unlock()?;
        Ok(Some(VideoPacket {
            pts,
            dts: pts,
            key,
            data,
        }))
    }
}

/// True when an Annex-B access unit holds an IDR slice (any random access picture for HEVC).
pub fn is_idr(data: &[u8], hevc: bool) -> bool {
    data.windows(4).filter(|w| w[..3] == [0, 0, 1]).any(|w| {
        if hevc {
            matches!((w[3] >> 1) & 63, 16..=21)
        } else {
            w[3] & 31 == 5
        }
    })
}

/// Extracts SPS/PPS (and VPS for HEVC) Annex-B NAL units from an encoded keyframe.
pub fn extract_parameter_sets(data: &[u8], hevc: bool) -> Vec<u8> {
    let starts: Vec<usize> = (0..data.len().saturating_sub(3))
        .filter(|&i| data[i..i + 3] == [0, 0, 1])
        .collect();
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let first = data[start + 3];
        let keep = if hevc {
            matches!((first >> 1) & 63, 32..=34)
        } else {
            matches!(first & 31, 7 | 8)
        };
        if keep {
            let mut end = starts.get(n + 1).copied().unwrap_or(data.len());
            while end > start + 4 && data[end - 1] == 0 {
                end -= 1;
            }
            out.push(0);
            out.extend_from_slice(&data[start..end]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idr_is_told_apart_from_parameter_sets_and_p_slices() {
        let sps_pps = [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2];
        let with = |nal: u8| [&sps_pps[..], &[0, 0, 1, nal, 9]].concat();
        assert!(is_idr(&with(0x65), false));
        assert!(!is_idr(&with(0x41), false));
        assert!(!is_idr(&sps_pps, false));
        assert!(is_idr(&[0, 0, 1, 19 << 1, 1], true));
        assert!(!is_idr(&[0, 0, 1, 1 << 1, 1], true));
    }

    #[test]
    fn the_queue_is_shorter_for_bigger_videos() {
        assert_eq!([queue_len(1280, 720), queue_len(1920, 1080), queue_len(2560, 1440), queue_len(7680, 4320)], [24, 24, 18, 8]);
    }

    fn size(w: u32, h: u32) -> (u32, u32) {
        output_size(w, h, VideoCodec::H264, None)
    }

    /// Left, top, width and height of the picture when `src` arrives in a session that started at `start`.
    fn placed(src: (u32, u32), start: (u32, u32)) -> (i32, i32, i32, i32) {
        let ((w, h), (out_w, out_h)) = (canvas(src.0, src.1), size(start.0, start.1));
        let r = fit_rect(w, h, out_w, out_h);
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn narrower_than_16_9_is_stretched_and_wider_is_kept() {
        assert_eq!(size(1440, 1080), (1920, 1080));
        assert_eq!(size(1568, 1080), (1920, 1080));
        assert_eq!(size(1280, 1024), (1820, 1024));
        assert_eq!(size(1920, 1200), (2134, 1200));
        assert_eq!(size(1920, 1080), (1920, 1080));
        assert_eq!(size(3440, 1440), (3440, 1440));
        assert_eq!(size(1080, 1920), (1080, 1920));
        assert_eq!(size(5120, 1440), (4096, 1152));
        assert_eq!(output_size(5120, 1440, VideoCodec::Hevc, None), (5120, 1440));
    }

    #[test]
    fn a_chosen_size_is_a_limit_that_keeps_the_shape_and_never_enlarges() {
        let limited = |src: (u32, u32), max| output_size(src.0, src.1, VideoCodec::H264, Some(max));
        // The stretch to 16:9 comes first, so a narrow source still fills the chosen size.
        for src in [(1440, 1080), (1568, 1080), (1280, 1080), (1920, 1080), (2560, 1440), (1920, 1200)] {
            assert_eq!(limited(src, (1920, 1080)), (1920, 1080), "{src:?}");
            assert_eq!(limited(src, (1280, 720)), (1280, 720), "{src:?}");
        }
        assert_eq!(limited((1366, 768), (1280, 720)), (1280, 720));
        assert_eq!(limited((1920, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(limited((1440, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(limited((3440, 1440), (1920, 1080)), (1920, 804));
        assert_eq!(limited((1080, 1920), (1280, 720)), (720, 1280));
        // The encoder's own limit still applies.
        assert_eq!(limited((7680, 2160), (8192, 8192)), (4096, 1152));
        for src in [(3440, 1440), (1440, 1080), (1366, 768), (2560, 1080), (1080, 1920)] {
            let ((w, h), (out_w, out_h)) = (canvas(src.0, src.1), limited(src, (1280, 720)));
            let r = fit_rect(w, h, out_w, out_h);
            assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, out_w as i32, out_h as i32), "no bars for {src:?}");
        }
    }

    #[test]
    fn a_mode_change_fills_a_16_9_output_and_never_squashes_an_ultrawide() {
        for src in [(1024, 768), (1280, 720), (1280, 960), (1280, 1024), (1360, 768), (1366, 768), (1440, 1080), (1920, 1200)] {
            assert_eq!(placed(src, (1920, 1080)), (0, 0, 1920, 1080), "{src:?}");
        }
        assert_eq!(placed((1920, 1080), (1440, 1080)), (0, 0, 1920, 1080));
        assert_eq!(placed((2560, 1080), (3440, 1440)), (0, 0, 3440, 1440));
        assert_eq!(placed((1920, 1080), (3440, 1440)), (440, 0, 2560, 1440));
        assert_eq!(placed((1440, 1080), (3440, 1440)), (440, 0, 2560, 1440));
        assert_eq!(placed((3440, 1440), (1920, 1080)), (0, 138, 1920, 802));
    }
}
