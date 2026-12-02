use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Command;
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

const PAYLOAD_FILES: [&str; 3] = ["recording_000.mkv", "events_000.mcap", "setup.json"];
const METADATA_FILE: &str = "meta.json";

#[derive(Clone)]
pub(super) struct UploadDestination(String);

impl FromStr for UploadDestination {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let (remote, path) = value.split_once(':').context("Expected REMOTE:PATH")?;
        ensure!(
            remote.len() > 1 && !remote.starts_with('-') && !remote.contains(['/', '\\']),
            "Use a named rclone remote such as walnut-ncp:walnut-recordings"
        );
        let path = path.trim_end_matches('/');
        ensure!(
            !path.is_empty() && !path.starts_with('/'),
            "Expected an S3 bucket name after the remote"
        );
        Ok(Self(format!("{remote}:{path}/")))
    }
}

#[cfg(windows)]
pub(super) fn start_background(session: &Path, destination: &UploadDestination) -> Result<PathBuf> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;

    use windows::Win32::System::Threading::DETACHED_PROCESS;

    let log_path = session.join("upload.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("Opening {}", log_path.display()))?;
    Command::new(std::env::current_exe()?)
        .arg("upload")
        .arg("--session")
        .arg(session)
        .arg("--upload-to")
        .arg(&destination.0)
        .stdin(Stdio::null())
        .stderr(log.try_clone()?)
        .stdout(log)
        .creation_flags(DETACHED_PROCESS.0)
        .spawn()
        .context("Launching the background upload")?;
    Ok(log_path)
}

pub(super) fn upload_session(session: &Path, destination: &UploadDestination) -> Result<()> {
    let session = fs::canonicalize(session).context("Opening the local session directory")?;
    let name = session
        .file_name()
        .and_then(|name| name.to_str())
        .context("The session needs a UTF-8 directory name")?;
    ensure!(
        name.strip_prefix("session_")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())),
        "Expected a recorder session_<timestamp> directory"
    );

    for file in PAYLOAD_FILES.into_iter().chain([METADATA_FILE]) {
        ensure!(
            fs::symlink_metadata(session.join(file))
                .with_context(|| format!("Opening session file {file}"))?
                .is_file(),
            "Expected a regular session file at {file}"
        );
    }
    let meta: Value = serde_json::from_reader(File::open(session.join(METADATA_FILE))?)
        .context("Reading the session metadata")?;
    ensure!(
        meta["mux_status"] == "complete",
        "The session is still unfinalized"
    );
    ensure!(
        meta["stream_errors"]
            .as_object()
            .is_none_or(|errors| errors.is_empty()),
        "The session has recording errors"
    );

    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(session.join(".upload.lock"))
        .context("Opening the upload lock")?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => bail!("This session is already being uploaded"),
        Err(TryLockError::Error(error)) => return Err(error).context("Locking the session upload"),
    }

    let remote = format!("{}{name}/", destination.0);
    println!("Uploading {} to {remote}", session.display());
    copy_files(&session, &remote, &PAYLOAD_FILES)?;
    // The destination can use meta.json as the completion marker for the whole session.
    copy_files(&session, &remote, &[METADATA_FILE])?;
    println!("Upload complete: {remote}");
    Ok(())
}

fn copy_files(session: &Path, destination: &str, files: &[&str]) -> Result<()> {
    let mut command = Command::new("rclone");
    command.current_dir(session).args([
        "copy",
        "--no-check-dest",
        "--s3-no-check-bucket",
        "--s3-no-head",
        // Use S3's multipart uploader because rclone's generic multi-thread copy reads the result.
        "--multi-thread-streams",
        "0",
        "--s3-chunk-size",
        "32Mi",
        "--s3-upload-cutoff",
        "64Mi",
        "--s3-upload-concurrency",
        "8",
        "--log-level",
        "INFO",
        "--stats",
        "10s",
    ]);
    for file in files {
        command.arg("--include").arg(format!("/{file}"));
    }
    let status = command
        .args(["--", ".", destination])
        .status()
        .context("Starting rclone. Install it and add it to PATH")?;
    ensure!(status.success(), "rclone exited with {status}");
    Ok(())
}
