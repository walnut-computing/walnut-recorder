use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Once};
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
const NOMINAL_FRAME_RATE: u32 = 120;

pub struct Encoder {
    texture_desc: Option<D3D11_TEXTURE2D_DESC>,
    samples: SyncSender<MediaStreamSample>,
    queued_frames: Arc<AtomicUsize>,
    worker: JoinHandle<Result<()>>,
}

impl Encoder {
    pub fn start(size: (u32, u32), path: PathBuf, h264: bool) -> Result<Self> {
        let (samples, rx) = mpsc::sync_channel(FRAME_QUEUE_CAPACITY);
        let (ready, prepared) = mpsc::sync_channel(1);
        let queued_frames = Arc::new(AtomicUsize::new(0));
        let worker_queue = queued_frames.clone();
        let worker = thread::Builder::new()
            .name("video-encoder".into())
            .spawn(move || {
                unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
                let result = transcode(path, size, h264, rx, ready.clone(), worker_queue).context(
                    "Encoding video with Media Foundation. Try --h264 if HEVC is unavailable",
                );
                unsafe { RoUninitialize() };
                let _ = ready.try_send(false);
                result
            })?;
        let encoder = Self {
            texture_desc: None,
            samples,
            queued_frames,
            worker,
        };
        match prepared.recv_timeout(Duration::from_secs(10)) {
            Ok(true) => Ok(encoder),
            Ok(false) | Err(RecvTimeoutError::Disconnected) => {
                encoder.finish()?;
                Err(anyhow!("Media Foundation stopped before requesting video frames"))
            }
            Err(RecvTimeoutError::Timeout) => {
                Err(anyhow!("Media Foundation did not request video frames during startup"))
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub fn enqueue(&mut self, frame: &Frame<'_>, timestamp: TimeSpan) -> Result<bool> {
        ensure!(
            !self.is_finished(),
            "The video encoder stopped receiving frames"
        );
        // The capture callback is the only sender, so the queue can only
        // shrink while it prepares a sample.
        if self.queued_frames.load(Ordering::Relaxed) >= FRAME_QUEUE_CAPACITY {
            return Ok(false);
        }
        if self.texture_desc.is_none() {
            let multithread: ID3D11Multithread = frame.device_context().cast()?;
            let _ = unsafe { multithread.SetMultithreadProtected(true) };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { frame.as_raw_texture().GetDesc(&mut desc) };
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            self.texture_desc = Some(desc);
        }
        // Each sample retains its own surface for as long as the media pipeline needs it.
        // MediaTranscoder does not reliably deliver MediaStreamSample::Processed for reuse.
        let mut texture = None;
        unsafe {
            frame
                .device()
                .CreateTexture2D(self.texture_desc.as_ref().unwrap(), None, Some(&mut texture))?
        };
        let texture: ID3D11Texture2D = texture.context("Allocating an encoder texture")?;
        let dxgi: IDXGISurface = texture.cast()?;
        let surface: IDirect3DSurface =
            unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi)? }.cast()?;
        let sample = MediaStreamSample::CreateFromDirect3D11Surface(&surface, timestamp)?;
        // Copy while the original capture frame is still checked out of its pool.
        unsafe {
            frame
                .device_context()
                .CopyResource(&texture, frame.as_raw_texture())
        };
        // Publish the count before the receiver can take this sample.
        self.queued_frames.fetch_add(1, Ordering::Relaxed);
        let Err(error) = self.samples.try_send(sample) else {
            return Ok(true);
        };
        self.queued_frames.fetch_sub(1, Ordering::Relaxed);
        match error {
            TrySendError::Full(_) => Ok(false),
            TrySendError::Disconnected(_) => Err(anyhow!("The video encoder disconnected")),
        }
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
    (width, height): (u32, u32),
    h264: bool,
    samples: Receiver<MediaStreamSample>,
    ready: SyncSender<bool>,
    queued_frames: Arc<AtomicUsize>,
) -> Result<()> {
    let input = VideoEncodingProperties::CreateUncompressed(
        &MediaEncodingSubtypes::Bgra8()?,
        width,
        height,
    )?;
    // Matching nominal rates lets MediaTranscoder preserve the submitted sample timestamps.
    input.FrameRate()?.SetNumerator(NOMINAL_FRAME_RATE)?;
    input.FrameRate()?.SetDenominator(1)?;
    let stream = MediaStreamSource::CreateFromDescriptor(&VideoStreamDescriptor::Create(&input)?)?;
    // Serve live frames on demand. The bounded capture queue absorbs short stalls
    // without asking Media Foundation to prefetch and retain extra GPU surfaces.
    stream.SetBufferTime(Duration::ZERO.into())?;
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
    let first_request = Once::new();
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
        let queued_frames = queued_frames.clone();
        // Defer the request while waiting for capture to produce another frame.
        let scheduled = ThreadPool::RunAsync(&WorkItemHandler::new(move |_| {
            let rx = samples.lock().unwrap_or_else(|err| err.into_inner());
            let sample = rx.recv().ok();
            if sample.is_some() {
                queued_frames.fetch_sub(1, Ordering::Relaxed);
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
        // Start capture once Media Foundation can consume frames on the prepared stream.
        first_request.call_once(|| {
            let _ = ready.try_send(true);
        });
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
    video.FrameRate()?.SetNumerator(NOMINAL_FRAME_RATE)?;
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
