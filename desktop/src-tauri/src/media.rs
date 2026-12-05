//! Container checks, duration and thumbnails through the FFmpeg command-line tools.
//! The Python server used PyAV; the desktop build calls `ffprobe` and `ffmpeg`, which ship next to the app.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::problem::Problem;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
// FFmpeg's AVERROR_INVALIDDATA and AVERROR_EOF tags from libavutil/error.h.
const INVALID_DATA: i64 = -1_094_995_529;
const END_OF_FILE: i64 = -541_478_725;

/// Finds a bundled tool: `FOTOSHARE_FFMPEG_DIR`, then next to the executable, then `PATH`.
pub fn tool(name: &str) -> PathBuf {
    let file = format!("{name}.exe");
    if let Ok(dir) = std::env::var("FOTOSHARE_FFMPEG_DIR") {
        let candidate = PathBuf::from(dir).join(&file);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(if cfg!(windows) { file } else { name.to_string() })
}

/// Runs a tool with a deadline, keeping execution failures distinct from an exit status.
fn run(program: &Path, args: &[&str], timeout: Duration) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Drain stdout on another thread so a large report cannot block the child.
    let mut pipe = child.stdout.take().expect("stdout is piped");
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut stdout = Vec::new();
        pipe.read_to_end(&mut stdout).map(|_| stdout)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => break Err(io::Error::new(io::ErrorKind::TimedOut, "process timed out")),
            Err(error) => break Err(error),
        }
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = status?;
    let stdout = reader.join().map_err(|_| io::Error::other("cannot read process output"))??;
    Ok((status, stdout))
}

pub fn availability_warnings() -> Vec<String> {
    ["ffprobe", "ffmpeg"]
        .into_iter()
        .filter_map(|name| {
            let failure = match run(&tool(name), &["-version"], Duration::from_secs(30)) {
                Ok((status, _)) if status.success() => return None,
                Ok((status, _)) => status.to_string(),
                Err(error) => error.to_string(),
            };
            Some(format!("{name} is unavailable. Video processing may be delayed. {failure}"))
        })
        .collect()
}

fn unavailable(tool: &str, path: &Path, error: impl std::fmt::Display) -> Problem {
    log::warn!("Media unavailable: {tool} failed for {}: {error}", path.display());
    Problem::new(503, "media_unavailable")
}

fn unreadable(detail: &str) -> Problem {
    Problem::new(415, "unreadable_container").with("detail", Value::String(detail.to_string()))
}

/// Validates the container and reads the duration before accepting an upload.
pub fn probe(path: &Path, extension: &str) -> std::result::Result<Option<f64>, Problem> {
    let path_text = path.to_string_lossy().to_string();
    let (status, output) = run(
        &tool("ffprobe"),
        &["-v", "error", "-protocol_whitelist", "file", "-print_format", "json", "-show_error", "-show_format", "-show_streams", &path_text],
        PROBE_TIMEOUT,
    )
    .map_err(|error| unavailable("ffprobe", path, error))?;
    let probe: Value = serde_json::from_slice(&output)
        .map_err(|error| unavailable("ffprobe", path, format_args!("{status}, invalid JSON: {error}")))?;
    if !status.success() {
        // A regular probe failure describes the unreadable input in its JSON report.
        // Missing input, I/O errors and a crashed probe leave the upload retryable.
        let code = probe["error"]["code"].as_i64();
        if status.code() == Some(1) && path.is_file() && matches!(code, Some(INVALID_DATA | END_OF_FILE)) {
            return Err(unreadable("ffprobe could not read the file"));
        }
        return Err(unavailable("ffprobe", path, format_args!("{status}, probe error code {code:?}")));
    }
    if !probe["format"]["format_name"].is_string() {
        return Err(unavailable("ffprobe", path, "missing container information"));
    }

    let format_name = probe["format"]["format_name"].as_str().unwrap_or("");
    let formats: Vec<&str> = format_name.split(',').collect();
    let accepted = if extension == ".webm" {
        formats.contains(&"webm")
    } else {
        formats.iter().any(|name| matches!(*name, "mov" | "mp4" | "3gp"))
    };
    if !accepted {
        return Err(Problem::new(415, "unsupported_media_type")
            .with("detail", Value::String(format!("Detected container: {format_name}"))));
    }

    let streams = probe["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|stream| {
            stream["codec_type"] == "video" && stream["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0
        })
        .ok_or_else(|| {
            Problem::new(415, "no_video_stream").with("detail", Value::String("The container has no video stream".into()))
        })?;

    let stream_duration = video["duration"].as_str().and_then(|value| value.parse::<f64>().ok());
    let format_duration = probe["format"]["duration"].as_str().and_then(|value| value.parse::<f64>().ok());
    let duration = stream_duration
        .filter(|value| *value != 0.0)
        .or(format_duration)
        .filter(|value| value.is_finite() && *value != 0.0);

    Ok(duration)
}

pub fn make_thumbnail(path: &Path, thumbnail: &Path) -> std::result::Result<Option<PathBuf>, Problem> {
    let path_text = path.to_string_lossy();
    let thumbnail_path = thumbnail.to_path_buf();
    let thumbnail_text = thumbnail_path.to_string_lossy().to_string();
    let made = run(
        &tool("ffmpeg"),
        &[
            "-v", "error", "-y", "-protocol_whitelist", "file", "-i", &path_text, "-frames:v", "1", "-vf",
            "scale='min(480,iw)':'min(360,ih)':force_original_aspect_ratio=decrease", "-q:v", "4", &thumbnail_text,
        ],
        PROBE_TIMEOUT,
    );
    if let Err(error) = &made {
        let _ = std::fs::remove_file(&thumbnail_path);
        return Err(unavailable("ffmpeg", path, error));
    }
    let thumbnail = if made.is_ok_and(|(status, _)| status.success()) && thumbnail_path.is_file() {
        Some(thumbnail_path)
    } else {
        let _ = std::fs::remove_file(&thumbnail_path);
        None
    };
    Ok(thumbnail)
}

#[cfg(all(test, windows))]
#[test]
fn tool_deadline_kills_a_slow_process() {
    let error = run(
        Path::new("powershell.exe"),
        &["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 10"],
        Duration::from_millis(100),
    ).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}
