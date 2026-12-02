use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use wasapi::{
    BufferFlags, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
};
use windows::Foundation::TimeSpan;
use windows_capture::capture::{
    CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;
use windows_capture::window::Window;

use super::events::{Event, Events, SessionEnd};
use super::{Clock, ComApartment, nv12_encoder, software_encoder, video_encoder};
use crate::audio_timeline::align_packet;

pub enum VideoSource {
    Window(Window),
    Monitor(Monitor),
}

impl TryFrom<VideoSource> for GraphicsCaptureItemType {
    type Error = windows::core::Error;

    fn try_from(source: VideoSource) -> Result<Self, Self::Error> {
        match source {
            VideoSource::Window(window) => window.try_into(),
            VideoSource::Monitor(monitor) => monitor.try_into(),
        }
    }
}

pub struct VideoSettings {
    path: PathBuf,
    events: Events,
    clock: Clock,
    h264: bool,
    max_fps: Option<NonZeroU32>,
}

enum Encoder {
    Nv12(nv12_encoder::Encoder),
    Software(software_encoder::Encoder),
    Buffered(video_encoder::Encoder),
}

impl Encoder {
    fn start(frame: &Frame<'_>, path: PathBuf, h264: bool) -> Result<Self> {
        let size = (frame.width(), frame.height());
        match nv12_encoder::Encoder::start(
            frame.device(),
            frame.device_context(),
            size,
            path.clone(),
            h264,
        ) {
            Ok(encoder) => Ok(Self::Nv12(encoder)),
            // A timed-out worker may still be opening the same output file.
            Err(error) if is_startup_timeout(&error) => Err(error),
            Err(error) => {
                eprintln!("Direct NV12 encoding unavailable: {error:#}");
                match software_encoder::Encoder::start(size, path.clone(), h264) {
                    Ok(encoder) => {
                        eprintln!("Using the software NV12 sink writer");
                        Ok(Self::Software(encoder))
                    }
                    Err(error) if is_startup_timeout(&error) => Err(error),
                    Err(error) => {
                        eprintln!(
                            "Software NV12 encoding unavailable; using buffered encoding: {error:#}"
                        );
                        video_encoder::Encoder::start(size, path, h264)
                            .map(Self::Buffered)
                            .context("Preparing buffered video encoder")
                    }
                }
            }
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Nv12(encoder) => encoder.is_finished(),
            Self::Software(encoder) => encoder.is_finished(),
            Self::Buffered(encoder) => encoder.is_finished(),
        }
    }

    fn enqueue(&mut self, frame: &mut Frame<'_>, pts: i64) -> Result<bool> {
        match self {
            Self::Nv12(encoder) => encoder.enqueue(frame, pts),
            Self::Software(encoder) => encoder.enqueue(frame, pts),
            Self::Buffered(encoder) => encoder.enqueue(frame, TimeSpan { Duration: pts }),
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Self::Nv12(encoder) => encoder.finish(),
            Self::Software(encoder) => encoder.finish(),
            Self::Buffered(encoder) => encoder.finish(),
        }
    }
}

fn is_startup_timeout(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
}

pub struct Video {
    path: PathBuf,
    events: Option<Events>,
    clock: Clock,
    h264: bool,
    encoder: Option<((u32, u32), Encoder)>,
    first_hns: Option<i64>,
    max_fps: Option<NonZeroU32>,
    next_frame_slot: u128,
    frames: u64,
    dropped: u64,
    rate_limited: u64,
    resized: bool,
}

impl Video {
    pub fn start(
        source: VideoSource,
        path: PathBuf,
        events: Events,
        clock: Clock,
        h264: bool,
        max_fps: Option<NonZeroU32>,
    ) -> Result<CaptureControl<Self, anyhow::Error>> {
        let capture = VideoSettings {
            path,
            events,
            clock,
            h264,
            max_fps,
        };
        let settings = Settings::new(
            source,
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

    pub fn encoder_finished(&self) -> bool {
        self.encoder
            .as_ref()
            .is_some_and(|(_, encoder)| encoder.is_finished())
    }

    pub fn finish(&mut self) -> VideoResult {
        self.events.take();
        let finalized = self
            .encoder
            .take()
            .context("No video frames were captured")
            .and_then(|(_, encoder)| encoder.finish())
            .and_then(|()| {
                ensure!(self.frames > 0, "No video frames were captured");
                Ok(())
            });
        VideoResult {
            first_qpc: self.first_hns.map(|hns| self.clock.hns_to_qpc(hns as u64)),
            frames: self.frames,
            dropped: self.dropped,
            rate_limited: self.rate_limited,
            resized: self.resized,
            finalized,
        }
    }
}

pub struct VideoResult {
    pub first_qpc: Option<u64>,
    pub frames: u64,
    pub dropped: u64,
    pub rate_limited: u64,
    pub resized: bool,
    pub finalized: Result<()>,
}

impl GraphicsCaptureApiHandler for Video {
    type Flags = VideoSettings;
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<VideoSettings>) -> Result<Self> {
        let VideoSettings {
            path,
            events,
            clock,
            h264,
            max_fps,
        } = ctx.flags;
        Ok(Self {
            path,
            events: Some(events),
            clock,
            h264,
            encoder: None,
            first_hns: None,
            max_fps,
            next_frame_slot: 0,
            frames: 0,
            dropped: 0,
            rate_limited: 0,
            resized: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        control: InternalCaptureControl,
    ) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        let hns = frame.timestamp()?.Duration;
        let capture_qpc = self.clock.hns_to_qpc(hns as u64);
        if capture_qpc < self.clock.start_qpc || !events.includes(capture_qpc) {
            return Ok(());
        }
        let size = (frame.width(), frame.height());
        match self.encoder.as_ref() {
            None => {
                // Windows can report window bounds before capture that differ from
                // the dimensions of the first frame delivered by the capture pool.
                let encoder = Encoder::start(frame, self.path.clone(), self.h264)
                    .context("Preparing video encoder for the first captured frame")?;
                self.encoder = Some((size, encoder));
            }
            Some((initial_size, _)) if size != *initial_size => {
                self.resized = true;
                control.stop();
                return Ok(());
            }
            Some(_) => {}
        }
        let pts = hns.saturating_sub(self.first_hns.unwrap_or(hns));
        // Use slots on the source timeline so a 120 fps cap on a 144 Hz display
        // doesn't skip every other frame as a minimum distance between frames would.
        let slot = self.max_fps.map(|fps| frame_slot(pts, fps));
        if slot.is_some_and(|slot| slot < self.next_frame_slot) {
            self.rate_limited += 1;
            return Ok(());
        }
        let (_, encoder) = self.encoder.as_mut().unwrap();
        if !encoder.enqueue(frame, pts)? {
            self.dropped += 1;
            return Ok(());
        }
        self.first_hns.get_or_insert(hns);
        if let Some(slot) = slot {
            self.next_frame_slot = slot + 1;
        }
        events.send(
            capture_qpc,
            Event::Video {
                frame_idx: self.frames,
                capture_qpc,
                pts_100ns: pts as u64,
                width: size.0,
                height: size.1,
            },
        );
        self.frames += 1;
        Ok(())
    }
}

fn frame_slot(pts_100ns: i64, max_fps: NonZeroU32) -> u128 {
    pts_100ns.max(0) as u128 * u128::from(max_fps.get()) / 10_000_000
}

#[cfg(test)]
mod rate_tests {
    use super::frame_slot;
    use std::num::NonZeroU32;

    #[test]
    fn frame_slots_preserve_the_requested_average_on_a_faster_display() {
        for fps in [60, 120] {
            let max_fps = NonZeroU32::new(fps).unwrap();
            let mut slots: Vec<_> = (0..144)
                .map(|frame| frame_slot(frame * 10_000_000 / 144, max_fps))
                .collect();
            slots.dedup();
            assert_eq!(slots.len(), fps as usize);
        }
    }
}

pub struct AudioResult {
    pub first_qpc: Option<u64>,
    pub frames: u64,
    pub captured: Result<()>,
    pub finalized: Result<()>,
}

pub fn start_audio(
    path: PathBuf,
    events: Events,
    clock: Clock,
    end: Arc<SessionEnd>,
) -> Result<(Value, JoinHandle<Result<AudioResult>>)> {
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let _com = ComApartment::new()?;
        capture_audio(&path, &events, clock, &end, tx)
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
    end: &SessionEnd,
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
    let stream_latency = client.get_stream_latency().unwrap_or(period).max(period);
    // Loopback can expose audio before the render endpoint plays it. Allow the
    // stream latency, one scheduling period, and a millisecond of wake jitter.
    let timestamp_lead_qpc = clock
        .hns_to_qpc(stream_latency.saturating_add(period).max(0) as u64)
        .saturating_add(clock.hz.div_ceil(1_000));
    let mut buffer = vec![0; client.get_buffer_size()? as usize * stride];
    let mut wav = Wav::create(path, &format)?;
    client.start_stream()?;
    ready.send(json!({
        "source": "probe", "device": device.get_friendlyname().ok(),
        "channels": format.get_nchannels(), "layout": format.get_dwchannelmask(),
        "sample_rate": sample_rate, "sample_bits": format.get_bitspersample(),
    }))?;

    let mut first = None;
    let mut seen_packet = false;
    let captured = (|| -> Result<()> {
        while !end.is_stopped() {
            match wake.wait_for_event(50) {
                Ok(()) | Err(WasapiError::EventTimeout) => {}
                Err(error) => return Err(error.into()),
            }
            while !end.is_stopped() && reader.get_next_packet_size()?.unwrap_or(0) > 0 {
                let (samples, info) = reader.read_from_device(&mut buffer)?;
                if samples == 0 {
                    break;
                }
                let received = Clock::now();
                let BufferFlags {
                    silent,
                    data_discontinuity,
                    timestamp_error,
                } = info.flags;
                // A startup flag has no previous packet to compare with.
                let discontinuity = seen_packet && data_discontinuity;
                seen_packet = true;
                // A loopback packet can arrive before the render timestamp reported for it.
                let packet_qpc = (u128::from(samples) * u128::from(clock.hz))
                    .div_ceil(u128::from(sample_rate)) as u64;
                let max_timestamp_lead = packet_qpc.saturating_add(timestamp_lead_qpc);
                let qpc = (!timestamp_error && info.timestamp > 0)
                    .then(|| clock.hns_to_qpc(info.timestamp))
                    .filter(|&qpc| qpc <= received.saturating_add(max_timestamp_lead));
                if qpc.is_some_and(|qpc| qpc < clock.start_qpc) {
                    continue;
                }
                let event_qpc = qpc.unwrap_or(received);
                if !events.includes(event_qpc) {
                    break;
                }
                first = first.or(qpc);
                let mut output_sample_offset = None;
                let mut skipped_samples = samples;
                if let Some(start) = first {
                    let (pad, skip) = qpc.map_or((0, 0), |qpc| {
                        align_packet(qpc, start, clock.hz, sample_rate, wav.frames, samples)
                    });
                    wav.pad(pad)?;
                    skipped_samples = skip;
                    if samples > skip {
                        let data = &mut buffer[skip as usize * stride..samples as usize * stride];
                        if silent {
                            data.fill(wav.silence);
                        }
                        wav.file.write_all(data)?;
                        output_sample_offset = Some(wav.frames);
                        wav.frames += u64::from(samples - skip);
                    }
                }
                events.send(
                    event_qpc,
                    Event::Audio {
                        first_sample_qpc: qpc,
                        samples,
                        output_sample_offset,
                        skipped_samples,
                        device_position: info.index,
                        silent,
                        discontinuity,
                        timestamp_error: qpc.is_none(),
                    },
                );
            }
        }
        Ok(())
    })();
    let stopped = client.stop_stream().context("Stopping WASAPI loopback");
    let result = AudioResult {
        first_qpc: first,
        frames: wav.frames,
        captured: captured.and(stopped),
        finalized: wav.finish().context("Finalizing loopback WAV"),
    };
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
        if frames == 0 {
            return Ok(());
        }
        let bytes = frames * u64::from(self.stride);
        let mut silence = std::io::repeat(self.silence).take(bytes);
        std::io::copy(&mut silence, &mut self.file)?;
        self.frames += frames;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let bytes = self.frames * u64::from(self.stride);
        self.file.seek(SeekFrom::Start(104 + bytes))?;
        if !bytes.is_multiple_of(2) {
            self.file.write_all(&[0])?;
        }
        self.file.seek(SeekFrom::Start(20))?;
        self.file
            .write_all(&(96 + bytes + bytes % 2).to_le_bytes())?;
        self.file.write_all(&bytes.to_le_bytes())?;
        self.file.write_all(&self.frames.to_le_bytes())?;
        self.file.flush()?;
        self.file.get_ref().set_len(104 + bytes + bytes % 2)?;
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

#[derive(Clone, Copy)]
pub struct MediaTracks {
    pub video_qpc: Option<u64>,
    pub audio_qpc: Option<u64>,
}

impl MediaTracks {
    pub fn start(self) -> Option<u64> {
        self.video_qpc.into_iter().chain(self.audio_qpc).min()
    }
}

pub fn mux(session: &Path, clock: Clock, tracks: MediaTracks) -> Result<()> {
    let start = tracks
        .start()
        .context("No finalized media streams to combine")?;
    let offset = |qpc| format!("{:.6}", (qpc - start) as f64 / clock.hz as f64);
    let mut command = ffmpeg();
    command
        .current_dir(session)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-n"]);
    if let Some(qpc) = tracks.video_qpc {
        command.args(["-itsoffset", &offset(qpc), "-i", "video.mp4"]);
    }
    if let Some(qpc) = tracks.audio_qpc {
        command.args(["-itsoffset", &offset(qpc), "-i", "audio.wav"]);
    }
    if tracks.video_qpc.is_some() {
        command.args(["-map", "0:v:0", "-c:v", "copy"]);
    }
    if tracks.audio_qpc.is_some() {
        let map = if tracks.video_qpc.is_some() {
            "1:a:0"
        } else {
            "0:a:0"
        };
        command.args(["-map", map, "-c:a", "flac", "-sample_fmt", "s32"]);
    }
    let status = command
        .args(["-f", "matroska", "recording_000.partial.mkv"])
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
    Ok(())
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    command
}
