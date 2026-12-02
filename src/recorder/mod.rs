mod adapter;
mod events;
mod input;
mod media;
mod present;
mod target;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use adapter::{GameAdapter, GenericAdapter};
use events::{Event, Events};
use input::Input;
use media::Video;
use present::PresentTrace;
use target::Target;

#[derive(Parser)]
#[command(
    version,
    about = "Record a Windows game window, system audio and focused input."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start recording an already running game.
    Record {
        #[arg(long)]
        exe: String,
        #[arg(long, default_value = "recordings")]
        out: PathBuf,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        dpi: Option<u32>,
        #[arg(long)]
        note: Option<String>,
        /// Use H.264 when the HEVC encoder is unavailable.
        #[arg(long)]
        h264: bool,
    },
}

#[derive(Clone, Copy)]
struct Clock {
    start_qpc: u64,
    start_ns: u64,
    hz: u64,
}

struct ComApartment;

impl ComApartment {
    fn new() -> Result<Self> {
        wasapi::initialize_mta().ok()?;
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { wasapi::deinitialize() };
    }
}

impl Clock {
    fn new() -> Result<Self> {
        let mut hz = 0;
        unsafe { QueryPerformanceFrequency(&mut hz)? };
        let before = Self::now();
        let time = unsafe { GetSystemTimePreciseAsFileTime() };
        let after = Self::now();
        let filetime = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        let start_ns = (filetime - 116_444_736_000_000_000) * 100;
        Ok(Self {
            start_qpc: before + (after - before) / 2,
            start_ns,
            hz: hz as u64,
        })
    }

    fn now() -> u64 {
        let mut ticks = 0;
        unsafe { QueryPerformanceCounter(&mut ticks) }
            .expect("QPC is available on Windows 10 and 11");
        ticks as u64
    }

    fn hns_to_qpc(self, hns: u64) -> u64 {
        ((u128::from(hns) * u128::from(self.hz) + 5_000_000) / 10_000_000) as u64
    }

    fn unix_ns(self, qpc: u64) -> u64 {
        let delta =
            (i128::from(qpc) - i128::from(self.start_qpc)) * 1_000_000_000 / i128::from(self.hz);
        (i128::from(self.start_ns) + delta) as u64
    }
}

pub fn run() -> Result<()> {
    let Commands::Record {
        exe,
        out,
        dpi,
        note,
        h264,
    } = Cli::parse().command;
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let _com = ComApartment::new()?;
    let target = Target::find(&exe)?;
    let mut adapter = GenericAdapter;
    ensure!(
        adapter.matches(&target),
        "The adapter does not support this game"
    );
    media::check_ffmpeg()?;
    let clock = Clock::new()?;
    fs::create_dir_all(&out)?;
    let session = fs::canonicalize(&out)?.join(format!("session_{}", clock.start_ns));
    fs::create_dir(&session)?;
    let mut setup = json!({
        "format_version": 1,
        "clock": {"qpc_frequency": clock.hz, "start_qpc": clock.start_qpc, "start_unix_ns": clock.start_ns},
        "target": {"source": "probe", "exe": target.path, "pid": target.pid, "window_title": target.title, "window_rect": target.rect()},
        "display": target.display(),
        "mouse": target::mouse_settings(dpi),
        "video": {"codec": if h264 { "h264" } else { "hevc" }, "nominal_fps": 120},
        "game_settings": adapter.read_settings(),
        "note": note.as_ref().map(|value| json!({"source": "user", "value": value})),
    });
    write_json(&session.join("setup.json"), &setup)?;

    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    let input = Input::register().context("Registering keyboard and mouse Raw Input")?;
    let (events, writer) = Events::start(&session.join("events_000.mcap"), clock)?;
    let video_path = session.join("video.mp4");
    let audio_path = session.join("audio.wav");
    let video = match Video::start(
        target.window,
        video_path.clone(),
        events.clone(),
        clock,
        h264,
    ) {
        Ok(video) => video,
        Err(error) => {
            drop(events);
            let _ = writer.join();
            return Err(error);
        }
    };
    let audio = media::start_audio(audio_path.clone(), events.clone(), clock, stop.clone());
    let (audio_setup, audio) = match audio {
        Ok(audio) => audio,
        Err(error) => {
            let callback = video.callback();
            let _ = video.stop();
            let _ = callback.lock().finish();
            drop(callback);
            drop(events);
            let _ = writer.join();
            return Err(error.context("Starting WASAPI loopback"));
        }
    };
    let present = match PresentTrace::start(target.pid, events.clone()) {
        Ok(trace) => Some(trace),
        Err(error) => {
            eprintln!("Present timing is unavailable: {error:#}");
            None
        }
    };
    setup["audio"] = audio_setup;
    setup["present_trace"] = json!(present.is_some());
    let setup_result = write_json(&session.join("setup.json"), &setup);
    println!(
        "Recording {}. Press Ctrl+C to stop.\n{}",
        target.title,
        session.display()
    );
    let focused_ticks = input.run(&target, &events, || {
        let now = Clock::now();
        if let Some(data) = adapter.poll(now) {
            events.send(now, Event::Game { data });
        }
        setup_result.is_err()
            || stop.load(Ordering::Relaxed)
            || video.is_finished()
            || audio.is_finished()
            || writer.is_finished()
    });
    let end_qpc = Clock::now();
    stop.store(true, Ordering::Relaxed);
    drop(input);

    let callback = video.callback();
    let captured = video.stop();
    let video = callback.lock().finish();
    drop(callback);
    let audio = audio.join();
    let etw = present.map(PresentTrace::finish).transpose();
    drop(events);
    let drops = writer.join();

    setup_result?;
    captured.context("Capture stopped with an error")?;
    let audio = audio.map_err(|_| anyhow!("WASAPI thread panicked"))??;
    let (video_qpc, video_frames, resized) = video?;
    let queue_overflows = drops.map_err(|_| anyhow!("MCAP writer panicked"))??;
    let etw_events_lost = etw.unwrap_or_else(|error| {
        eprintln!("ETW shut down with an error: {error:#}");
        None
    });
    let audio_qpc = audio.first_qpc.filter(|_| audio.frames > 0);
    let media_start = media::mux(&session, clock, video_qpc, audio_qpc)?;
    write_json(
        &session.join("meta.json"),
        &json!({
            "exe": target.path, "window_title": target.title, "adapter": adapter.id(),
            "game_summary": adapter.summarize(), "note": note,
            "start_qpc": clock.start_qpc, "end_qpc": end_qpc, "end_unix_ns": clock.unix_ns(end_qpc),
            "focused_qpc_ticks": focused_ticks, "media_start_qpc": media_start,
            "video_start_qpc": video_qpc, "audio_start_qpc": audio_qpc,
            "video_frames": video_frames, "audio_samples_per_channel": audio.frames,
            "queue_overflows": queue_overflows, "etw_events_lost": etw_events_lost,
            "window_resized": resized,
        }),
    )?;
    for file in [video_path, audio_path] {
        if let Err(error) = fs::remove_file(&file) {
            eprintln!("Could not remove {}: {error}", file.display());
        }
    }
    println!("Saved {}", session.display());
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    serde_json::to_writer_pretty(File::create(path)?, value)?;
    Ok(())
}
