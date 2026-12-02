mod agit_dpi;
mod events;
mod hardware;
mod input;
mod media;
mod nv12_encoder;
mod present;
mod software_encoder;
mod target;
mod upload;
mod video_encoder;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use crate::game_adapters;
use events::{Event, Events, SessionEnd};
use input::Input;
use media::{MediaTracks, Video};
use present::PresentTrace;
use target::Target;
use upload::UploadDestination;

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
    Record(RecordArgs),
    /// Read a game's locally saved settings without starting a recording.
    Settings {
        /// Game executable name, or its full path for install-local settings.
        #[arg(long)]
        exe: PathBuf,
    },
    /// Upload a previously finalized session and wait for the result.
    Upload {
        #[arg(long)]
        session: PathBuf,
        #[arg(long, value_name = "REMOTE:PATH")]
        upload_to: UploadDestination,
    },
}

#[derive(Args)]
struct RecordArgs {
    #[arg(long)]
    exe: String,
    #[arg(long, default_value = "recordings")]
    out: PathBuf,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    dpi: Option<u32>,
    /// In-game mouse sensitivity in the game's own units.
    #[arg(long, value_parser = parse_sensitivity)]
    sensitivity: Option<f64>,
    /// In-game aim-down-sights sensitivity in the game's own units.
    #[arg(long, value_parser = parse_sensitivity)]
    ads_sensitivity: Option<f64>,
    /// Mouse polling rate in Hz, as configured on the device.
    #[arg(long)]
    polling_hz: Option<NonZeroU32>,
    /// Save the in-game Overwatch mouse sensitivity entered by the user.
    #[arg(long, value_name = "VALUE")]
    overwatch_sensitivity: Option<f64>,
    #[arg(long)]
    note: Option<String>,
    /// Use H.264 when the HEVC encoder is unavailable.
    #[arg(long)]
    h264: bool,
    /// Cap the average recording frame rate to reduce video capture and encoding load.
    #[arg(long)]
    max_fps: Option<NonZeroU32>,
    /// Send the finalized session to an HTTPS S3 upload server in the background.
    #[arg(long, value_name = "REMOTE:PATH")]
    upload_to: Option<UploadDestination>,
}

fn parse_sensitivity(value: &str) -> Result<f64, String> {
    let sensitivity: f64 = value
        .parse()
        .map_err(|_| "Expected a non-negative number".to_owned())?;
    if !sensitivity.is_finite() || sensitivity < 0.0 {
        return Err("Expected a finite, non-negative number".to_owned());
    }
    Ok(sensitivity)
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
    match Cli::parse().command {
        Commands::Record(args) => record(args),
        Commands::Settings { exe } => {
            let adapter = game_adapters::for_executable(&exe);
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "exe": exe,
                    "adapter": adapter.id(),
                    "executable_version": target::executable_version(&exe),
                    "game_settings": adapter.read_settings(),
                }))?
            );
            Ok(())
        }
        Commands::Upload { session, upload_to } => upload::upload_session(&session, &upload_to),
    }
}

fn record(args: RecordArgs) -> Result<()> {
    let RecordArgs {
        exe,
        out,
        dpi,
        sensitivity,
        ads_sensitivity,
        polling_hz,
        overwatch_sensitivity,
        note,
        h264,
        max_fps,
        upload_to,
    } = args;
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let _com = ComApartment::new()?;
    let target = Target::find(&exe)?;
    let mut adapter = game_adapters::for_executable(&target.path);
    let mut game_settings = adapter.read_settings();
    if let Some(sensitivity) = overwatch_sensitivity {
        ensure!(
            adapter.id() == "overwatch",
            "--overwatch-sensitivity requires Overwatch.exe"
        );
        ensure!(
            sensitivity.is_finite() && sensitivity > 0.0,
            "--overwatch-sensitivity must be a finite positive number"
        );
        let settings = game_settings.get_or_insert_with(|| json!({}));
        settings["mouse_sensitivity"] = json!(sensitivity);
        settings["mouse_sensitivity_source"] = json!("user");
    }
    media::check_ffmpeg()?;
    let hardware = hardware::snapshot();
    let executable_version = target::executable_version(&target.path);
    let clock = Clock::new()?;
    let agit = if dpi.is_none() {
        agit_dpi::AgitDpi::detect()
    } else {
        None
    };
    let agit_dpi = agit.as_ref().and_then(agit_dpi::AgitDpi::read);
    fs::create_dir_all(&out)?;
    let session = fs::canonicalize(&out)?.join(format!("session_{}", clock.start_ns));
    fs::create_dir(&session)?;
    let mut mouse = target::mouse_settings(dpi);
    if let Some(value) = agit_dpi {
        mouse["dpi"] = json!({"source": agit_dpi::SOURCE, "value": value});
    }
    for (key, value) in [
        ("in_game_sensitivity", sensitivity.map(Value::from)),
        ("ads_sensitivity", ads_sensitivity.map(Value::from)),
        ("polling_hz", polling_hz.map(|hz| Value::from(hz.get()))),
    ] {
        if let Some(value) = value {
            mouse[key] = json!({"source": "user", "value": value});
        }
    }
    let mut setup = json!({
        "format_version": 1,
        "clock": {"qpc_frequency": clock.hz, "start_qpc": clock.start_qpc, "start_unix_ns": clock.start_ns},
        "target": {"source": "probe", "exe": target.path, "pid": target.pid, "window_title": target.title, "window_rect": target.rect(), "executable_version": executable_version},
        "display": target.display(),
        "hardware": hardware,
        "mouse": mouse,
        "video": {"codec": if h264 { "h264" } else { "hevc" }, "nominal_fps": 120, "max_fps": max_fps},
        "game_settings": game_settings,
        "note": note.as_ref().map(|value| json!({"source": "user", "value": value})),
    });
    write_json(&session.join("setup.json"), &setup)?;

    let end = Arc::new(SessionEnd::default());
    let signal = end.clone();
    ctrlc::set_handler(move || {
        signal.stop();
    })?;
    let input = Input::register().context("Registering keyboard and mouse Raw Input")?;
    let (events, writer) = Events::start(&session.join("events_000.mcap"), clock, end.clone())?;
    let dpi_watcher = agit.and_then(|agit| match agit.watch(events.clone(), agit_dpi) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            eprintln!("MAPLE AGIT MOUSE DPI tracking is unavailable: {error}");
            None
        }
    });
    let video_path = session.join("video.mp4");
    let audio_path = session.join("audio.wav");
    let mut errors = BTreeMap::new();
    let video = report(
        Video::start(
            target.window,
            video_path.clone(),
            events.clone(),
            clock,
            h264,
            max_fps,
        ),
        "video",
        &mut errors,
    );
    let video_callback = video.as_ref().map(|video| video.callback());
    let audio = report(
        media::start_audio(audio_path.clone(), events.clone(), clock, end.clone())
            .context("Starting WASAPI loopback"),
        "audio",
        &mut errors,
    )
    .map(|(audio_setup, worker)| {
        setup["audio"] = audio_setup;
        worker
    });
    let present = match PresentTrace::start(target.pid, events.clone()) {
        Ok(trace) => Some(trace),
        Err(error) => {
            eprintln!("Present timing is unavailable: {error:#}");
            None
        }
    };
    setup["present_trace"] = json!(present.is_some());
    let setup_written = report(
        write_json(&session.join("setup.json"), &setup),
        "setup",
        &mut errors,
    )
    .is_some();
    if video.is_some() || audio.is_some() {
        println!(
            "Recording {}. Press Ctrl+C to stop.\n{}",
            target.title,
            session.display()
        );
    }
    let mut audio_stop_reported = false;
    let focused_ticks = input.run(&target, &events, &end, clock, || {
        if !setup_written || end.is_stopped() || writer.is_finished() {
            return true;
        }
        let now = Clock::now();
        if let Some(data) = adapter.poll(now) {
            events.send(now, Event::Game { data });
        }
        let audio_stopped = audio.as_ref().is_none_or(|audio| audio.is_finished());
        let video_stopped = video.as_ref().is_some_and(|video| video.is_finished())
            || video_callback
                .as_ref()
                .and_then(|callback| callback.try_lock())
                .is_some_and(|video| video.encoder_finished());
        if video_stopped || (video.is_none() && audio_stopped) || end.is_stopped() {
            return true;
        }
        if audio.is_some() && audio_stopped && video.is_some() && !audio_stop_reported {
            eprintln!("Audio capture ended. Video capture continues.");
            audio_stop_reported = true;
        }
        false
    });
    let end_qpc = end.stop();
    drop(input);
    if let Some((stop, worker)) = dpi_watcher {
        drop(stop);
        if worker.join().is_err() {
            eprintln!("MAPLE AGIT MOUSE DPI tracking stopped unexpectedly.");
        }
    }

    let etw = present.map(PresentTrace::finish).transpose();
    let video = video.zip(video_callback).map(|(video, callback)| {
        let capture = if video.is_finished() {
            video.wait()
        } else {
            video.stop()
        };
        report(
            capture.context("Stopping Windows Graphics Capture"),
            "video",
            &mut errors,
        );
        callback.lock().finish()
    });
    let audio = audio.and_then(|audio| {
        report(
            audio
                .join()
                .map_err(|_| anyhow!("WASAPI thread panicked"))
                .and_then(|result| result),
            "audio",
            &mut errors,
        )
    });
    drop(events);
    let queue_overflows = report(
        writer
            .join()
            .map_err(|_| anyhow!("MCAP writer panicked"))
            .and_then(|result| result),
        "events",
        &mut errors,
    );
    let etw_events_lost = etw.unwrap_or_else(|error| {
        eprintln!("ETW shut down with an error: {error:#}");
        None
    });

    let mut tracks = MediaTracks {
        video_qpc: None,
        audio_qpc: None,
    };
    let (video_start, video_frames, video_dropped, video_rate_limited, resized) =
        video.map_or((None, 0, 0, 0, false), |video| {
            if report(video.finalized, "video", &mut errors).is_some() {
                tracks.video_qpc = video.first_qpc.filter(|_| video.frames > 0);
            }
            (
                video.first_qpc,
                video.frames,
                video.dropped,
                video.rate_limited,
                video.resized,
            )
        });
    let (audio_start, audio_frames) = audio.map_or((None, 0), |audio| {
        report(audio.captured, "audio", &mut errors);
        if report(audio.finalized, "audio", &mut errors).is_some() {
            tracks.audio_qpc = audio.first_qpc.filter(|_| audio.frames > 0);
        }
        (audio.first_qpc, audio.frames)
    });
    let mut meta = json!({
        "exe": target.path, "window_title": target.title, "adapter": adapter.id(),
        "game_summary": adapter.summarize(), "note": note,
        "start_qpc": clock.start_qpc, "end_qpc": end_qpc, "end_unix_ns": clock.unix_ns(end_qpc),
        "focused_qpc_ticks": focused_ticks, "media_start_qpc": tracks.start(),
        "video_start_qpc": video_start, "audio_start_qpc": audio_start,
        "video_frames": video_frames, "audio_samples_per_channel": audio_frames,
        "video_frames_dropped": video_dropped, "queue_overflows": queue_overflows,
        "video_frames_skipped_by_rate_limit": video_rate_limited,
        "etw_events_lost": etw_events_lost, "window_resized": resized,
        "stream_errors": errors, "mux_status": "pending",
        "mux_tracks": {"video": tracks.video_qpc.is_some(), "audio": tracks.audio_qpc.is_some()},
    });
    let meta_path = session.join("meta.json");
    if tracks.start().is_none() {
        meta["mux_status"] = json!("no_media");
        write_json(&meta_path, &meta)?;
        return Err(anyhow!(
            "No media could be finalized. See {}",
            meta_path.display()
        ));
    }
    write_json(&meta_path, &meta)?;
    if let Err(error) = media::mux(&session, clock, tracks) {
        meta["mux_status"] = json!("failed");
        meta["mux_error"] = json!(format!("{error:#}"));
        write_json(&meta_path, &meta)?;
        return Err(error);
    }
    meta["mux_status"] = json!("complete");
    write_json(&meta_path, &meta)?;
    for (file, muxed) in [
        (video_path, tracks.video_qpc.is_some()),
        (audio_path, tracks.audio_qpc.is_some()),
    ] {
        if muxed && let Err(error) = fs::remove_file(&file) {
            eprintln!("Could not remove {}: {error}", file.display());
        }
    }
    println!("Saved {}", session.display());
    ensure!(
        errors.is_empty(),
        "Recording was incomplete. See {}",
        meta_path.display()
    );
    if let Some(destination) = upload_to {
        match upload::start_background(&session, &destination) {
            Ok(log) => println!("Upload started in the background. See {}", log.display()),
            Err(error) => eprintln!("Could not start upload: {error:#}"),
        }
    }
    Ok(())
}

fn report<T>(
    result: Result<T>,
    stream: &'static str,
    errors: &mut BTreeMap<&'static str, Vec<String>>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!("{stream}: {error:#}");
            errors.entry(stream).or_default().push(format!("{error:#}"));
            None
        }
    }
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let temp = path.with_extension("json.tmp");
    let file = File::create(&temp)?;
    serde_json::to_writer_pretty(&file, value)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)?;
    Ok(())
}
