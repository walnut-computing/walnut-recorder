#[cfg(any(windows, test))]
#[path = "recorder/audio_timeline.rs"]
mod audio_timeline;

#[cfg(any(windows, test))]
mod game_adapters;

#[cfg(windows)]
mod recorder;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    recorder::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("Walnut Recorder requires Windows 10 or 11.");
    std::process::ExitCode::FAILURE
}
