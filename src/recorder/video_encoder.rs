use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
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
use windows::core::{HSTRING, Interface};
use windows_capture::frame::Frame;

const FRAME_QUEUE_CAPACITY: usize = 8;

pub(super) fn nominal_fps(h264: bool) -> u32 {
    // Media Foundation rejected the 4K H.264 profile with a 120 fps nominal rate.
    // Each sample still carries its original capture timestamp.
    if h264 { 30 } else { 120 }
}

pub struct Encoder {
    desc: D3D11_TEXTURE2D_DESC,
    samples: SyncSender<MediaStreamSample>,
    queued: Arc<AtomicUsize>,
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
        let (samples, rx) = mpsc::sync_channel(FRAME_QUEUE_CAPACITY);
        let queued = Arc::new(AtomicUsize::new(0));
        let worker_queue = queued.clone();
        let worker = thread::Builder::new()
            .name("video-encoder".into())
            .spawn(move || {
                unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
                let result = transcode(path, desc.Width, desc.Height, h264, rx, worker_queue).with_context(|| {
                    let codec = if h264 { "H.264" } else { "HEVC" };
                    format!(
                        "Encoding {codec} at {}x{} with Media Foundation",
                        desc.Width, desc.Height
                    )
                });
                unsafe { RoUninitialize() };
                result
            })?;
        Ok(Self {
            desc,
            samples,
            queued,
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
        // The capture callback is the sole producer. Consumers can only free queue space.
        if self.queued.load(Ordering::Relaxed) >= FRAME_QUEUE_CAPACITY {
            return Ok(false);
        }
        // The media pipeline owns each copied surface for the lifetime of its sample.
        let mut texture = None;
        unsafe {
            frame
                .device()
                .CreateTexture2D(&self.desc, None, Some(&mut texture))?
        };
        let texture: ID3D11Texture2D = texture.context("Allocating an encoder texture")?;
        let dxgi: IDXGISurface = texture.cast()?;
        let surface: IDirect3DSurface =
            unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi)? }.cast()?;
        unsafe {
            frame
                .device_context()
                .CopyResource(&texture, frame.as_raw_texture())
        };
        let sample = MediaStreamSample::CreateFromDirect3D11Surface(&surface, timestamp)?;
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.samples.try_send(sample).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return Err(anyhow!("The video encoder disconnected"));
        }
        Ok(true)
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
    queued: Arc<AtomicUsize>,
) -> Result<()> {
    let input = VideoEncodingProperties::CreateUncompressed(
        &MediaEncodingSubtypes::Bgra8()?,
        width,
        height,
    )?;
    let fps = nominal_fps(h264);
    input.FrameRate()?.SetNumerator(fps)?;
    input.FrameRate()?.SetDenominator(1)?;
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
        if let Ok(rx) = samples.try_lock() {
            match rx.try_recv() {
                Ok(sample) => {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    return request.SetSample(&sample);
                }
                Err(TryRecvError::Disconnected) => return request.SetSample(None),
                Err(TryRecvError::Empty) => {}
            }
        }
        let deferral = request.GetDeferral()?;
        let completion = deferral.clone();
        let samples = samples.clone();
        let queued = queued.clone();
        let source = stream.clone();
        // Defer only requests that would otherwise block waiting for a frame.
        let scheduled = ThreadPool::RunAsync(&WorkItemHandler::new(move |_| {
            let rx = samples.lock().unwrap_or_else(|err| err.into_inner());
            let sample = rx.recv().ok();
            if sample.is_some() {
                queued.fetch_sub(1, Ordering::Relaxed);
            }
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
    video.FrameRate()?.SetNumerator(fps)?;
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
