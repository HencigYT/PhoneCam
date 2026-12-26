//! H.264 / H.265 decoding with Media Foundation, on the GPU when it can.

use std::mem::ManuallyDrop;
use std::sync::LazyLock;

use phonecam_core::h264patch;
use phonecam_core::nv12::Picture;
use phonecam_core::protocol::{CODEC_HEVC, Config};
use windows::Win32::Foundation::{E_UNEXPECTED, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, Result};

use crate::lang::t;

/// Starts Media Foundation, once for the whole program.
static STARTED: LazyLock<bool> = LazyLock::new(|| {
    // SAFETY: no preconditions; it stays started until the program ends.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.is_ok()
});

fn create_mft(subtype: GUID) -> Option<IMFTransform> {
    if !*STARTED {
        return None;
    }
    // SAFETY: the list MFTEnumEx returns has `count` entries and is ours to
    // free; every entry is taken out of it exactly once.
    unsafe {
        // Fails only if the thread already uses COM another way, which works too.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let mut list = std::ptr::null_mut();
        let mut count = 0;
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )
        .ok()?;
        let found: Vec<IMFActivate> = (0..count as usize)
            .filter_map(|i| list.add(i).read())
            .collect();
        CoTaskMemFree(Some(list.cast()));
        found
            .iter()
            .find_map(|activate| activate.ActivateObject().ok())
    }
}

/// Bit 0: H.264, bit 1: H.265.
pub fn codecs() -> u8 {
    u8::from(create_mft(MFVideoFormat_H264).is_some())
        | u8::from(create_mft(MFVideoFormat_HEVC).is_some()) << 1
}

/// Two 32-bit numbers in one attribute, as sizes and rates are stored.
fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
    _manager: IMFDXGIDeviceManager,
}

impl Gpu {
    fn new(mft: &IMFTransform) -> Result<Self> {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        // SAFETY: every out pointer is a local that outlives its call, and the
        // manager handed to the decoder is a COM object it keeps alive itself.
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.ok_or(E_UNEXPECTED)?;
            let _ = device
                .cast::<ID3D10Multithread>()?
                .SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(E_UNEXPECTED)?;
            manager.ResetDevice(&device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            Ok(Self {
                context: device.GetImmediateContext()?,
                device,
                staging: None,
                _manager: manager,
            })
        }
    }

    /// Copies one decoded picture to memory the CPU can read, and shows it there.
    /// (Locking the decoder's own buffer is far slower.)
    fn read(
        &mut self,
        buffer: &IMFDXGIBuffer,
        show: impl FnOnce(&[u8], usize, usize),
    ) -> Result<()> {
        // SAFETY: out pointers are locals. A mapped NV12 texture is RowPitch
        // bytes wide, with `Height` rows of Y and half as many of UV; the slice
        // ends before Unmap.
        unsafe {
            let mut texture = None::<ID3D11Texture2D>;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
            let texture = texture.ok_or(E_UNEXPECTED)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let same = |d: &D3D11_TEXTURE2D_DESC| {
                (d.Width, d.Height, d.Format) == (desc.Width, desc.Height, desc.Format)
            };
            let staging = match self.staging.take() {
                Some((staging, d)) if same(&d) => staging,
                _ => {
                    let readable = D3D11_TEXTURE2D_DESC {
                        ArraySize: 1,
                        MipLevels: 1,
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                        ..desc
                    };
                    let mut staging = None;
                    self.device
                        .CreateTexture2D(&readable, None, Some(&mut staging))?;
                    staging.ok_or(E_UNEXPECTED)?
                }
            };
            self.context.CopySubresourceRegion(
                &staging,
                0,
                0,
                0,
                0,
                &texture,
                buffer.GetSubresourceIndex()?,
                None,
            );
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let (pitch, height) = (map.RowPitch as usize, desc.Height as usize);
            show(
                std::slice::from_raw_parts(map.pData.cast(), pitch * (height + height / 2)),
                pitch,
                height,
            );
            self.context.Unmap(&staging, 0);
            self.staging = Some((staging, desc));
        }
        Ok(())
    }
}

/// What the decoder said about its pictures.
struct Output {
    width: u32,
    height: u32,
    stride: usize,
    full_range: bool,
    /// The decoder brings its own samples (always so on the GPU).
    own_samples: bool,
    buffer_size: u32,
}

pub struct Decoder {
    mft: IMFTransform,
    gpu: Option<Gpu>,
    output: Output,
    h264: bool,
    width: u32,
    height: u32,
}

impl Decoder {
    pub fn new(config: &Config) -> std::result::Result<Self, String> {
        let h264 = config.codec != CODEC_HEVC;
        let subtype = if h264 {
            MFVideoFormat_H264
        } else {
            MFVideoFormat_HEVC
        };
        let mft = create_mft(subtype).ok_or_else(|| {
            if h264 {
                t("Nincs H.264 dekóder a rendszerben", "No H.264 decoder on this system").to_owned()
            } else {
                t(
                    "Nincs H.265 dekóder: telepítsd a „HEVC Video Extensions” bővítményt, vagy válts H.264-re",
                    "No H.265 decoder: install \"HEVC Video Extensions\" or switch to H.264",
                )
                .to_owned()
            }
        })?;
        let gpu = prepare(&mft);
        set_input(&mft, subtype, config).map_err(|e| {
            let text = t(
                "A dekóder nem fogadja el a formátumot",
                "The decoder rejects the format",
            );
            format!(
                "{text} ({}x{}, 0x{:08X})",
                config.width,
                config.height,
                e.code().0
            )
        })?;
        let output = choose_output(&mft).map_err(|_| {
            t(
                "A dekóder nem ad NV12 kimenetet",
                "The decoder has no NV12 output",
            )
            .to_owned()
        })?;
        // SAFETY: plain notifications without a parameter; optional for the decoder.
        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(Self {
            mft,
            gpu,
            output,
            h264,
            width: config.width,
            height: config.height,
        })
    }

    pub fn hardware(&self) -> bool {
        self.gpu.is_some()
    }

    pub fn decode(
        &mut self,
        key: bool,
        pts_us: i64,
        data: &[u8],
        show: &mut dyn FnMut(&Picture, i64),
    ) -> Result<()> {
        // Key frames say how pictures are ordered; "never reordered" makes the
        // decoder hand them out at once.
        let patched = if key && self.h264 {
            h264patch::no_reorder(data)
        } else {
            None
        };
        let sample = sample_from(patched.as_deref().unwrap_or(data), pts_us, key)?;
        // SAFETY: the sample is a valid COM object.
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(show)?;
                // SAFETY: as above.
                unsafe { self.mft.ProcessInput(0, &sample, 0) }?;
            }
            result => result?,
        }
        self.drain(show)
    }

    /// Shows every picture that is ready.
    fn drain(&mut self, show: &mut dyn FnMut(&Picture, i64)) -> Result<()> {
        for _ in 0..16 {
            let sample = if self.output.own_samples {
                None
            } else {
                // A new one every time: the software decoder fails on key frames
                // when it gets back a sample it already filled.
                let size = self
                    .output
                    .buffer_size
                    .max(self.output.width * self.output.height * 3 / 2);
                // SAFETY: no preconditions.
                unsafe {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                    Some(sample)
                }
            };
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            };
            let mut status = 0;
            // SAFETY: `out` is one buffer, as the call says. Whatever is in it
            // afterwards is ours, and is taken out exactly once.
            let (result, sample) = unsafe {
                let result = self
                    .mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
                drop(ManuallyDrop::take(&mut out.pEvents));
                (result, ManuallyDrop::take(&mut out.pSample))
            };
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        self.emit(&sample, show)?;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output = choose_output(&self.mft)?
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn emit(&mut self, sample: &IMFSample, show: &mut dyn FnMut(&Picture, i64)) -> Result<()> {
        let output = &self.output;
        // SAFETY: plain getters.
        let (pts, buffer) = unsafe { (sample.GetSampleTime()? / 10, sample.GetBufferByIndex(0)?) };
        // The coded size may be larger (1088 rows for 1080).
        let width = (self.width.min(output.width) & !1) as usize;
        let height = (self.height.min(output.height) & !1) as usize;
        let mut view = |data: &[u8], pitch: usize, rows: usize| {
            let Some((y, uv)) = data.split_at_checked(pitch * rows) else {
                return;
            };
            let picture = Picture {
                y,
                y_pitch: pitch,
                uv,
                uv_pitch: pitch,
                width,
                height,
                full_range: output.full_range,
            };
            if picture.is_complete() {
                show(&picture, pts);
            }
        };

        if let Some(gpu) = &mut self.gpu
            && let Ok(texture) = buffer.cast::<IMFDXGIBuffer>()
        {
            return gpu.read(&texture, view);
        }
        let rows = output.height as usize;
        if let Ok(buffer) = buffer.cast::<IMF2DBuffer2>() {
            let (mut first_row, mut pitch) = (std::ptr::null_mut(), 0);
            let (mut start, mut length) = (std::ptr::null_mut(), 0);
            // SAFETY: the buffer says where its memory starts and how long it
            // is; the slice ends before Unlock2D.
            unsafe {
                buffer.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut first_row,
                    &mut pitch,
                    &mut start,
                    &mut length,
                )?;
                if let Ok(pitch) = usize::try_from(pitch) {
                    let before = first_row.offset_from(start) as usize;
                    view(
                        std::slice::from_raw_parts(first_row, length as usize - before),
                        pitch,
                        rows,
                    );
                }
                return buffer.Unlock2D();
            }
        }
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        // SAFETY: Lock gives `length` readable bytes until Unlock.
        unsafe {
            buffer.Lock(&mut start, None, Some(&mut length))?;
            view(
                std::slice::from_raw_parts(start, length as usize),
                output.stride,
                rows,
            );
            buffer.Unlock()
        }
    }
}

/// Asks for low delay and, if possible, the GPU. A decoder that knows neither
/// still works, only slower.
fn prepare(mft: &IMFTransform) -> Option<Gpu> {
    let mut on_gpu = false;
    // SAFETY: plain setters; the VARIANT lives through the call.
    unsafe {
        if let Ok(attributes) = mft.GetAttributes() {
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            on_gpu = attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
        }
        if let Ok(codec) = mft.cast::<ICodecAPI>() {
            let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(1u32));
        }
    }
    if on_gpu && std::env::var_os("PHONECAM_SOFTWARE_DECODE").is_none() {
        Gpu::new(mft).ok()
    } else {
        None
    }
}

fn set_input(mft: &IMFTransform, subtype: GUID, config: &Config) -> Result<()> {
    let fps = if config.fps > 0 { config.fps } else { 30 };
    // SAFETY: plain setters on a new object.
    unsafe {
        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.width, config.height))?;
        input.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mft.SetInputType(0, &input, 0)
    }
}

/// Selects the decoder's NV12 output.
fn choose_output(mft: &IMFTransform) -> Result<Output> {
    for i in 0.. {
        // SAFETY: plain getters and setters.
        unsafe {
            let kind = mft.GetOutputAvailableType(0, i)?;
            if kind.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            mft.SetOutputType(0, &kind, 0)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            let info = mft.GetOutputStreamInfo(0)?;
            let provides =
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            return Ok(Output {
                width,
                height,
                stride: kind.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width) as usize,
                full_range: kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok()
                    == Some(MFNominalRange_0_255.0 as u32),
                own_samples: info.dwFlags & provides as u32 != 0,
                buffer_size: info.cbSize,
            });
        }
    }
    Err(MF_E_NO_MORE_TYPES.into())
}

fn sample_from(data: &[u8], pts_us: i64, key: bool) -> Result<IMFSample> {
    // SAFETY: the buffer has room for `data.len()` bytes and is locked while
    // they are copied.
    unsafe {
        let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut start = std::ptr::null_mut();
        buffer.Lock(&mut start, None, None)?;
        start.copy_from_nonoverlapping(data.as_ptr(), data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts_us.saturating_mul(10))?;
        if key {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        Ok(sample)
    }
}
