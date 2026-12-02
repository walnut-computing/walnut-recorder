use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use wasapi::{
    BufferFlags, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
};
use windows_capture::capture::{
    CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler,
};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::*;
use windows_capture::window::Window;

use super::events::{Event, Events};
use super::{Clock, ComApartment};

pub struct Video {
    path: PathBuf,
    events: Events,
    clock: Clock,
    codec: VideoSettingsSubType,
    encoder: Option<VideoEncoder>,
    first_hns: i64,
    frames: u64,
    size: (u32, u32),
    resized: bool,
}

impl Video {
    pub fn start(
        window: Window,
        path: PathBuf,
        events: Events,
        clock: Clock,
        h264: bool,
    ) -> Result<CaptureControl<Self, anyhow::Error>> {
        let codec = if h264 {
            VideoSettingsSubType::H264
        } else {
            VideoSettingsSubType::HEVC
        };
        let capture = Self {
            path,
            events,
            clock,
            codec,
            encoder: None,
            first_hns: 0,
            frames: 0,
            size: (0, 0),
            resized: false,
        };
        let settings = Settings::new(
            window,
            CursorCaptureSettings::Default,
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            capture,
        );
        Self::start_free_threaded(settings).context("Starting Windows Graphics Capture")
    }

    pub fn finish(&mut self) -> Result<(u64, u64, bool)> {
        self.encoder
            .take()
            .context("No video frames were captured")?
            .finish()
            .context("Finalizing Windows Media Foundation video")?;
        Ok((
            self.clock.hns_to_qpc(self.first_hns as u64),
            self.frames,
            self.resized,
        ))
    }
}

impl GraphicsCaptureApiHandler for Video {
    type Flags = Self;
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<Self>) -> Result<Self> {
        Ok(ctx.flags)
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        control: InternalCaptureControl,
    ) -> Result<()> {
        let hns = frame.timestamp()?.Duration;
        let capture_qpc = self.clock.hns_to_qpc(hns as u64);
        if capture_qpc < self.clock.start_qpc {
            return Ok(());
        }
        let size = (frame.width(), frame.height());
        if self.encoder.is_none() {
            self.size = size;
            self.first_hns = hns;
            self.encoder = Some(
                VideoEncoder::new(
                    VideoSettingsBuilder::new(size.0, size.1)
                        .sub_type(self.codec)
                        .frame_rate(120)
                        .bitrate(40_000_000),
                    AudioSettingsBuilder::new().disabled(true),
                    ContainerSettingsBuilder::new(),
                    &self.path,
                )
                .context("Opening the video encoder. Try --h264 if HEVC is unavailable")?,
            );
        }
        if size != self.size {
            self.resized = true;
            control.stop();
            return Ok(());
        }
        self.encoder.as_mut().unwrap().send_frame(frame)?;
        self.events.send(
            capture_qpc,
            Event::Video {
                frame_idx: self.frames,
                capture_qpc,
                pts_100ns: hns.saturating_sub(self.first_hns) as u64,
                width: size.0,
                height: size.1,
            },
        );
        self.frames += 1;
        Ok(())
    }
}

pub struct AudioResult {
    pub first_qpc: Option<u64>,
    pub frames: u64,
}

pub fn start_audio(
    path: PathBuf,
    events: Events,
    clock: Clock,
    stop: Arc<AtomicBool>,
) -> Result<(Value, JoinHandle<Result<AudioResult>>)> {
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let _com = ComApartment::new()?;
        capture_audio(&path, &events, clock, &stop, tx)
    });
    match rx.recv() {
        Ok(setup) => Ok((setup, worker)),
        Err(_) => {
            worker
                .join()
                .map_err(|_| anyhow!("WASAPI thread panicked"))??;
            Err(anyhow!("WASAPI did not initialize"))
        }
    }
}

fn capture_audio(
    path: &Path,
    events: &Events,
    clock: Clock,
    stop: &AtomicBool,
    ready: SyncSender<Value>,
) -> Result<AudioResult> {
    let enumerator = DeviceEnumerator::new()?;
    let device = enumerator.get_default_device(Direction::Render)?;
    let mut client = device.get_iaudioclient()?;
    let format = client.get_mixformat()?;
    let (period, _) = client.get_device_period()?;
    client.initialize_client(
        &format,
        Direction::Capture,
        StreamMode::EventsShared {
            autoconvert: false,
            buffer_duration_hns: period,
        },
        None,
    )?;
    let wake = client.set_get_eventhandle()?;
    let reader = client.get_audiocaptureclient()?;
    let stride = format.get_blockalign() as usize;
    let sample_rate = u64::from(format.get_samplespersec());
    let mut buffer = vec![0; client.get_buffer_size()? as usize * stride];
    let mut wav = Wav::create(path, &format)?;
    client.start_stream()?;
    ready.send(json!({
        "source": "probe", "device": device.get_friendlyname().ok(),
        "channels": format.get_nchannels(), "layout": format.get_dwchannelmask(),
        "sample_rate": sample_rate, "sample_bits": format.get_bitspersample(),
    }))?;

    let mut first = None;
    while !stop.load(Ordering::Relaxed) {
        match wake.wait_for_event(50) {
            Ok(()) | Err(WasapiError::EventTimeout) => {}
            Err(error) => return Err(error.into()),
        }
        while reader.get_next_packet_size()?.unwrap_or(0) > 0 && !stop.load(Ordering::Relaxed) {
            let (mut samples, info) = reader.read_from_device(&mut buffer)?;
            if samples == 0 {
                break;
            }
            let received = Clock::now();
            let BufferFlags {
                silent,
                data_discontinuity,
                timestamp_error,
            } = info.flags;
            let qpc =
                (!timestamp_error && info.timestamp > 0).then(|| clock.hns_to_qpc(info.timestamp));
            if qpc.is_some_and(|qpc| qpc < clock.start_qpc) {
                continue;
            }
            events.send(
                qpc.unwrap_or(received),
                Event::Audio {
                    first_sample_qpc: qpc,
                    samples,
                    device_position: info.index,
                    silent,
                    discontinuity: data_discontinuity,
                    timestamp_error: qpc.is_none(),
                },
            );
            let Some(start) = first.or(qpc) else { continue };
            first = Some(start);
            let mut skip = 0;
            if let Some(qpc) = qpc.filter(|_| data_discontinuity) {
                let expected = ((u128::from(qpc.saturating_sub(start)) * u128::from(sample_rate)
                    + u128::from(clock.hz / 2))
                    / u128::from(clock.hz)) as u64;
                wav.pad(expected.saturating_sub(wav.frames))?;
                skip = wav.frames.saturating_sub(expected).min(u64::from(samples)) as u32;
            }
            let data = &mut buffer[skip as usize * stride..samples as usize * stride];
            samples -= skip;
            if silent {
                data.fill(wav.silence);
            }
            wav.file.write_all(data)?;
            wav.frames += u64::from(samples);
        }
    }
    let result = AudioResult {
        first_qpc: first,
        frames: wav.frames,
    };
    let stop_result = client.stop_stream();
    wav.finish()?;
    stop_result?;
    Ok(result)
}

struct Wav {
    file: BufWriter<File>,
    frames: u64,
    stride: u32,
    silence: u8,
}

impl Wav {
    fn create(path: &Path, format: &WaveFormat) -> Result<Self> {
        let subtype: u32 = match format.get_subformat()? {
            SampleType::Int => 1,
            SampleType::Float => 3,
        };
        let stride = format.get_blockalign();
        let bits = format.get_bitspersample();
        ensure!(
            (1..=8).contains(&format.get_nchannels()),
            "FLAC supports up to 8 channels"
        );
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(b"RF64\xff\xff\xff\xffWAVEds64\x1c\0\0\0")?;
        file.write_all(&[0; 28])?;
        file.write_all(b"fmt \x28\0\0\0\xfe\xff")?;
        file.write_all(&format.get_nchannels().to_le_bytes())?;
        file.write_all(&format.get_samplespersec().to_le_bytes())?;
        file.write_all(&format.get_avgbytespersec().to_le_bytes())?;
        file.write_all(&(stride as u16).to_le_bytes())?;
        file.write_all(&bits.to_le_bytes())?;
        file.write_all(&22u16.to_le_bytes())?;
        file.write_all(&format.get_validbitspersample().to_le_bytes())?;
        file.write_all(&format.get_dwchannelmask().to_le_bytes())?;
        // WAVEFORMATEXTENSIBLE PCM or IEEE float subtype GUID, little endian.
        file.write_all(&subtype.to_le_bytes())?;
        file.write_all(b"\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71")?;
        file.write_all(b"data\xff\xff\xff\xff")?;
        Ok(Self {
            file,
            frames: 0,
            stride,
            silence: if bits == 8 { 128 } else { 0 },
        })
    }

    fn pad(&mut self, frames: u64) -> Result<()> {
        let bytes = frames * u64::from(self.stride);
        let mut silence = std::io::repeat(self.silence).take(bytes);
        std::io::copy(&mut silence, &mut self.file)?;
        self.frames += frames;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let bytes = self.frames * u64::from(self.stride);
        if !bytes.is_multiple_of(2) {
            self.file.write_all(&[0])?;
        }
        self.file.seek(SeekFrom::Start(20))?;
        self.file
            .write_all(&(96 + bytes + bytes % 2).to_le_bytes())?;
        self.file.write_all(&bytes.to_le_bytes())?;
        self.file.write_all(&self.frames.to_le_bytes())?;
        self.file.flush()?;
        Ok(())
    }
}

pub fn check_ffmpeg() -> Result<()> {
    let status = ffmpeg()
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .context("Install FFmpeg and put ffmpeg.exe on PATH")?;
    ensure!(status.success(), "FFmpeg version check failed");
    Ok(())
}

pub fn mux(session: &Path, clock: Clock, video_qpc: u64, audio_qpc: Option<u64>) -> Result<u64> {
    let start = video_qpc.min(audio_qpc.unwrap_or(video_qpc));
    let offset = |qpc| format!("{:.6}", (qpc - start) as f64 / clock.hz as f64);
    let mut command = ffmpeg();
    command.current_dir(session).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-n",
        "-itsoffset",
        &offset(video_qpc),
        "-i",
        "video.mp4",
    ]);
    if let Some(qpc) = audio_qpc {
        command.args([
            "-itsoffset",
            &offset(qpc),
            "-i",
            "audio.wav",
            "-map",
            "1:a:0",
            "-c:a",
            "flac",
            "-sample_fmt",
            "s32",
        ]);
    }
    let status = command
        .args([
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-f",
            "matroska",
            "recording_000.partial.mkv",
        ])
        .status()
        .context("Running FFmpeg")?;
    ensure!(
        status.success(),
        "FFmpeg mux failed. Intermediate files are in {}",
        session.display()
    );
    std::fs::rename(
        session.join("recording_000.partial.mkv"),
        session.join("recording_000.mkv"),
    )?;
    Ok(start)
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    command
}
