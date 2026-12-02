use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, IUnknown, Interface, PCWSTR, Ref, implement};
use windows_capture::frame::Frame;

use super::ComApartment;

const SURFACE_COUNT: usize = 16;
pub(super) const QUEUE_CAPACITY: usize = 8;
const NOMINAL_FPS: u32 = 120;
const SOFTWARE_NOMINAL_FPS: u32 = 30;
const LAST_FRAME_DURATION: i64 = 10_000_000 / NOMINAL_FPS as i64;

struct Surface {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
}

pub(super) struct VideoFrame<T> {
    pub data: T,
    pub pts: i64,
}

#[implement(IMFAsyncCallback)]
struct RecycleSurface {
    free: SyncSender<Surface>,
    surface: Mutex<Option<Surface>>,
}

impl IMFAsyncCallback_Impl for RecycleSurface_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, _: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        if let Some(surface) = self.surface.lock().unwrap().take() {
            let _ = self.free.try_send(surface);
        }
        Ok(())
    }
}

pub struct Encoder {
    converter: Converter,
    free: Receiver<Surface>,
    recycle: SyncSender<Surface>,
    frames: SyncSender<VideoFrame<Surface>>,
    worker: JoinHandle<Result<()>>,
}

impl Encoder {
    pub fn start(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        (width, height): (u32, u32),
        path: PathBuf,
        h264: bool,
    ) -> Result<Self> {
        ensure!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "NV12 requires even dimensions"
        );
        let multithread: ID3D11Multithread = context.cast()?;
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let converter = Converter::new(device, context, width, height)?;
        let (recycle, free) = mpsc::sync_channel(SURFACE_COUNT);
        for _ in 0..SURFACE_COUNT {
            recycle.send(converter.create_surface(device, width, height)?)?;
        }

        let (frames, pending) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (ready, prepared) = mpsc::sync_channel(1);
        let worker_recycle = recycle.clone();
        let device = device.clone();
        let worker = thread::Builder::new()
            .name("video-encoder".into())
            .spawn(move || {
                let _com = ComApartment::new()?;
                let _mf = MediaFoundation::start()?;
                let (writer, stream) = open_video(&path, Some(&device), width, height, h264)?;
                if ready.send(()).is_ok() {
                    write_video(
                        &writer,
                        stream,
                        pending,
                        |writer, stream, frame, duration| {
                            write_sample(writer, stream, frame, duration, &worker_recycle)
                        },
                    )?;
                }
                Ok(())
            })?;
        let encoder = Self {
            converter,
            free,
            recycle,
            frames,
            worker,
        };
        match prepared.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => Ok(encoder),
            Err(RecvTimeoutError::Disconnected) => {
                encoder.finish()?;
                Err(anyhow!("The sink writer stopped during startup"))
            }
            Err(RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timed out preparing the sink writer",
            )
            .into()),
        }
    }

    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub fn enqueue(&self, frame: &Frame<'_>, pts: i64) -> Result<bool> {
        ensure!(
            !self.is_finished(),
            "The video encoder stopped receiving frames"
        );
        let surface = match self.free.try_recv() {
            Ok(surface) => surface,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => {
                return Err(anyhow!("The surface pool disconnected"));
            }
        };
        self.converter.convert(frame, &surface)?;
        match self.frames.try_send(VideoFrame { data: surface, pts }) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(frame)) => {
                // No sample owns this surface. The next conversion uses the same D3D context.
                self.recycle
                    .try_send(frame.data)
                    .context("Returning the unused NV12 surface")?;
                Ok(false)
            }
            Err(TrySendError::Disconnected(_)) => Err(anyhow!("The video encoder disconnected")),
        }
    }

    pub fn finish(self) -> Result<()> {
        drop(self.frames);
        self.worker
            .join()
            .map_err(|_| anyhow!("Video encoder thread panicked"))?
    }
}

struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let device: ID3D11VideoDevice = device.cast()?;
        let context: ID3D11VideoContext1 = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: NOMINAL_FPS,
            Denominator: 1,
        };
        let config = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&config)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
            })
        }
    }

    fn create_surface(&self, device: &ID3D11Device, width: u32, height: u32) -> Result<Surface> {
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture: ID3D11Texture2D = texture.context("Creating NV12 surface")?;
            let mut view = None;
            self.device.CreateVideoProcessorOutputView(
                &texture,
                &self.enumerator,
                &view_desc,
                Some(&mut view),
            )?;
            Ok(Surface {
                texture,
                view: view.context("Creating NV12 output view")?,
            })
        }
    }

    fn convert(&self, frame: &Frame<'_>, surface: &Surface) -> Result<()> {
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        unsafe {
            let mut input = None;
            self.device
                .CreateVideoProcessorInputView(
                    frame.as_raw_texture(),
                    &self.enumerator,
                    &desc,
                    Some(&mut input),
                )
                .context("Creating capture input view")?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &surface.view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("Converting captured frame to NV12")
        }
    }
}

pub(super) struct MediaFoundation;

impl MediaFoundation {
    pub(super) fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub(super) fn open_video(
    path: &Path,
    device: Option<&ID3D11Device>,
    width: u32,
    height: u32,
    h264: bool,
) -> Result<(IMFSinkWriter, u32)> {
    let url: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let nominal_fps = device.map_or(SOFTWARE_NOMINAL_FPS, |_| NOMINAL_FPS);
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs = attrs.context("Creating sink writer attributes")?;
        if let Some(device) = device {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("Creating the Media Foundation D3D manager")?;
            manager.ResetDevice(device, token)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        let writer = MFCreateSinkWriterFromURL(PCWSTR(url.as_ptr()), None, &attrs)
            .context("Creating the MP4 sink writer")?;
        let output = video_type(
            if h264 {
                &MFVideoFormat_H264
            } else {
                &MFVideoFormat_HEVC
            },
            width,
            height,
            nominal_fps,
        )?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, 40_000_000)?;
        let stream = writer.AddStream(&output)?;
        let input = video_type(&MFVideoFormat_NV12, width, height, nominal_fps)?;
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        writer
            .SetInputMediaType(stream, &input, None)
            .context("Configuring the NV12 input")?;
        writer.BeginWriting()?;
        Ok((writer, stream))
    }
}

fn video_type(subtype: &GUID, width: u32, height: u32, nominal_fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(nominal_fps) << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1_u64 << 32) | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(media)
    }
}

pub(super) fn write_video<T>(
    writer: &IMFSinkWriter,
    stream: u32,
    pending: Receiver<VideoFrame<T>>,
    mut write: impl FnMut(&IMFSinkWriter, u32, VideoFrame<T>, i64) -> Result<()>,
) -> Result<()> {
    let mut frames = pending.into_iter();
    let mut current = frames.next().context("No video frames were captured")?;
    for next in frames {
        let duration = (next.pts - current.pts).max(1);
        write(writer, stream, current, duration)?;
        current = next;
    }
    write(writer, stream, current, LAST_FRAME_DURATION)?;
    unsafe { writer.Finalize() }.context("Finalizing the MP4 video")
}

fn write_sample(
    writer: &IMFSinkWriter,
    stream: u32,
    frame: VideoFrame<Surface>,
    duration: i64,
    free: &SyncSender<Surface>,
) -> Result<()> {
    unsafe {
        let buffer =
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &frame.data.texture, 0, false)?;
        let buffer_2d: IMF2DBuffer = buffer.cast()?;
        buffer.SetCurrentLength(buffer_2d.GetContiguousLength()?)?;
        let tracked = MFCreateTrackedSample()?;
        let sample: IMFSample = tracked.cast()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(frame.pts)?;
        sample.SetSampleDuration(duration)?;
        // The encoder may retain the GPU buffer after WriteSample returns.
        let recycle: IMFAsyncCallback = RecycleSurface {
            free: free.clone(),
            surface: Mutex::new(Some(frame.data)),
        }
        .into();
        tracked.SetAllocator(&recycle, None::<&IUnknown>)?;
        writer
            .WriteSample(stream, &sample)
            .context("Writing an encoded video sample")
    }
}
