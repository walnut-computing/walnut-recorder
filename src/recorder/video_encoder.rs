use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Media::Core::{
    MediaStreamSample, MediaStreamSource, MediaStreamSourceErrorStatus,
    MediaStreamSourceSampleRequestedEventArgs, MediaStreamSourceStartingEventArgs,
    VideoStreamDescriptor,
};
use windows::Media::MediaProperties::{
    ContainerEncodingProperties, MediaEncodingProfile, MediaEncodingSubtypes,
    VideoEncodingProperties,
};
use windows::Media::Transcoding::MediaTranscoder;
use windows::Storage::{FileAccessMode, StorageFile};
use windows::System::Threading::{ThreadPool, WorkItemHandler};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{AgileReference, HSTRING, IInspectable, Interface};
use windows_capture::frame::Frame;

const FRAME_SLOTS: usize = 8;

struct Slot {
    texture: ID3D11Texture2D,
    surface: AgileReference<IDirect3DSurface>,
    busy: Arc<AtomicBool>,
}

pub struct Encoder {
    slots: Vec<Slot>,
    samples: SyncSender<MediaStreamSample>,
    worker: JoinHandle<Result<()>>,
}

impl Encoder {
    pub fn start(frame: &Frame<'_>, path: PathBuf, h264: bool) -> Result<Self> {
        let multithread: ID3D11Multithread = frame.device_context().cast()?;
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.as_raw_texture().GetDesc(&mut desc) };
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        let mut slots = Vec::with_capacity(FRAME_SLOTS);
        for _ in 0..FRAME_SLOTS {
            let mut texture = None;
            unsafe {
                frame
                    .device()
                    .CreateTexture2D(&desc, None, Some(&mut texture))?
            };
            let texture: ID3D11Texture2D = texture.context("Allocating an encoder texture")?;
            let dxgi: IDXGISurface = texture.cast()?;
            let surface = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi)? }.cast()?;
            slots.push(Slot {
                texture,
                surface: AgileReference::new(&surface)?,
                busy: Arc::new(AtomicBool::new(false)),
            });
        }

        let (samples, rx) = mpsc::sync_channel(FRAME_SLOTS);
        let worker = thread::Builder::new()
            .name("video-encoder".into())
            .spawn(move || {
                unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
                let result = transcode(path, desc.Width, desc.Height, h264, rx).context(
                    "Encoding video with Media Foundation. Try --h264 if HEVC is unavailable",
                );
                unsafe { RoUninitialize() };
                result
            })?;
        Ok(Self {
            slots,
            samples,
            worker,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub fn enqueue(&self, frame: &Frame<'_>, timestamp: TimeSpan) -> Result<bool> {
        ensure!(
            !self.is_finished(),
            "The video encoder stopped receiving frames"
        );
        let Some(slot) = self
            .slots
            .iter()
            .find(|slot| !slot.busy.load(Ordering::Acquire))
        else {
            return Ok(false);
        };
        // The capture callback is serialized. Only Processed can free a submitted slot.
        slot.busy.store(true, Ordering::Relaxed);
        let result = (|| {
            let sample = MediaStreamSample::CreateFromDirect3D11Surface(
                &slot.surface.resolve()?,
                timestamp,
            )?;
            let busy = slot.busy.clone();
            let released = AtomicBool::new(false);
            sample.Processed(&TypedEventHandler::<MediaStreamSample, IInspectable>::new(
                move |_, _| {
                    if !released.swap(true, Ordering::Relaxed) {
                        busy.store(false, Ordering::Release);
                    }
                    Ok(())
                },
            ))?;
            // Queue the GPU copy while the original WGC frame is still checked out of its pool.
            unsafe {
                frame
                    .device_context()
                    .CopyResource(&slot.texture, frame.as_raw_texture())
            };
            match self.samples.try_send(sample) {
                Ok(()) => Ok(true),
                Err(TrySendError::Full(_)) => Ok(false),
                Err(TrySendError::Disconnected(_)) => {
                    Err(anyhow!("The video encoder disconnected"))
                }
            }
        })();
        if !matches!(result, Ok(true)) {
            slot.busy.store(false, Ordering::Release);
        }
        result
    }

    pub fn finish(self) -> Result<()> {
        drop(self.samples);
        self.worker
            .join()
            .map_err(|_| anyhow!("Video encoder thread panicked"))?
    }
}

fn transcode(
    path: PathBuf,
    width: u32,
    height: u32,
    h264: bool,
    samples: Receiver<MediaStreamSample>,
) -> Result<()> {
    let input = VideoEncodingProperties::CreateUncompressed(
        &MediaEncodingSubtypes::Bgra8()?,
        width,
        height,
    )?;
    let stream = MediaStreamSource::CreateFromDescriptor(&VideoStreamDescriptor::Create(&input)?)?;
    stream.SetBufferTime(Duration::from_millis(30).into())?;
    stream.Starting(&TypedEventHandler::<
        MediaStreamSource,
        MediaStreamSourceStartingEventArgs,
    >::new(|_, args| {
        args.as_ref()
            .ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?
            .Request()?
            .SetActualStartPosition(TimeSpan { Duration: 0 })
    }))?;
    let samples = Arc::new(Mutex::new(samples));
    stream.SampleRequested(&TypedEventHandler::<
        MediaStreamSource,
        MediaStreamSourceSampleRequestedEventArgs,
    >::new(move |stream, args| {
        let missing = || windows::core::Error::from_hresult(E_FAIL);
        let stream = stream.as_ref().ok_or_else(missing)?.clone();
        let request = args.as_ref().ok_or_else(missing)?.Request()?;
        let deferral = request.GetDeferral()?;
        let completion = deferral.clone();
        let samples = samples.clone();
        let source = stream.clone();
        // Waiting for a frame must not block the thread that dispatches Processed events.
        let scheduled = ThreadPool::RunAsync(&WorkItemHandler::new(move |_| {
            let rx = samples.lock().unwrap_or_else(|err| err.into_inner());
            let sample = rx.recv().ok();
            let sent = request.SetSample(sample.as_ref());
            drop(rx);
            let completed = completion.Complete();
            let result = sent.and(completed);
            if result.is_err() {
                let _ = source.NotifyError(MediaStreamSourceErrorStatus::Other);
            }
            result
        }));
        if let Err(error) = scheduled {
            let _ = deferral.Complete();
            let _ = stream.NotifyError(MediaStreamSourceErrorStatus::Other);
            return Err(error);
        }
        Ok(())
    }))?;

    let video = VideoEncodingProperties::new()?;
    video.SetSubtype(&if h264 {
        MediaEncodingSubtypes::H264()?
    } else {
        MediaEncodingSubtypes::Hevc()?
    })?;
    video.SetWidth(width)?;
    video.SetHeight(height)?;
    video.SetBitrate(40_000_000)?;
    video.FrameRate()?.SetNumerator(120)?;
    video.FrameRate()?.SetDenominator(1)?;
    video.PixelAspectRatio()?.SetNumerator(1)?;
    video.PixelAspectRatio()?.SetDenominator(1)?;
    let container = ContainerEncodingProperties::new()?;
    container.SetSubtype(&MediaEncodingSubtypes::Mpeg4()?)?;
    let profile = MediaEncodingProfile::new()?;
    profile.SetVideo(&video)?;
    profile.SetContainer(&container)?;

    File::create(&path)?;
    let path: Vec<_> = path.as_os_str().encode_wide().collect();
    // The session path is canonicalized by the caller. StorageFile wants an ordinary Win32 path.
    let verbatim: Vec<_> = r"\\?\".encode_utf16().collect();
    let unc: Vec<_> = r"UNC\".encode_utf16().collect();
    let path = if let Some(rest) = path.strip_prefix(verbatim.as_slice()) {
        if let Some(network_path) = rest.strip_prefix(unc.as_slice()) {
            HSTRING::from_wide(
                &r"\\"
                    .encode_utf16()
                    .chain(network_path.iter().copied())
                    .collect::<Vec<_>>(),
            )
        } else {
            HSTRING::from_wide(rest)
        }
    } else {
        HSTRING::from_wide(&path)
    };
    let file = StorageFile::GetFileFromPathAsync(&path)?.join()?;
    let output = file.OpenAsync(FileAccessMode::ReadWrite)?.join()?;
    let transcoder = MediaTranscoder::new()?;
    transcoder.SetHardwareAccelerationEnabled(true)?;
    let job = transcoder
        .PrepareMediaStreamSourceTranscodeAsync(&stream, &output, &profile)?
        .join()?;
    ensure!(
        job.CanTranscode()?,
        "Media Foundation rejected the video profile: {:?}",
        job.FailureReason()?
    );
    job.TranscodeAsync()?.join()?;
    Ok(())
}
