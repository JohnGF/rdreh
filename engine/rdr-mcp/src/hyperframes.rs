//! Local HyperFrames rendering and artifact verification.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;
use tokio::process::Command;

pub const TOOL: &str = "render_html_video";
pub const CATEGORY: &str = "video";

pub fn tool_json() -> Value {
    json!({
        "name": TOOL,
        "description": "Render a trusted local HyperFrames HTML composition to an MP4 and verify its video stream and duration with ffprobe.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "composition_path": { "type": "string", "description": "Absolute path to the composition HTML file. Its directory is the HyperFrames project root." },
                "output_path": { "type": "string", "description": "Absolute path to a new .mp4 file in an existing directory." },
                "preset": { "type": "string", "enum": ["draft", "looks", "delivery"], "default": "looks" }
            },
            "required": ["composition_path", "output_path"],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "output_path": { "type": "string" },
                "duration_seconds": { "type": "number", "exclusiveMinimum": 0 },
                "preset": { "type": "string", "enum": ["draft", "looks", "delivery"] }
            },
            "required": ["output_path", "duration_seconds", "preset"],
            "additionalProperties": false
        },
        "annotations": { "readOnlyHint": false, "destructiveHint": false }
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Preset {
    Draft,
    #[default]
    Looks,
    Delivery,
}

impl Preset {
    fn quality(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Looks => "looks",
            Self::Delivery => "delivery",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderArgs {
    composition_path: PathBuf,
    output_path: PathBuf,
    #[serde(default)]
    preset: Preset,
}

fn checked_path(path: &Path, extension: &str, field: &str) -> Result<(), String> {
    if !path.is_absolute() || path.extension() != Some(OsStr::new(extension)) {
        return Err(format!(
            "invalid_argument: {field} must be an absolute .{extension} path"
        ));
    }
    Ok(())
}

fn executable() -> PathBuf {
    if let Some(path) = std::env::var_os("LAYA_HYPERFRAMES_BIN") {
        return path.into();
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local =
            PathBuf::from(home).join(".local/share/laya/hyperframes/node_modules/.bin/hyperframes");
        if local.is_file() {
            return local;
        }
    }
    PathBuf::from("hyperframes")
}

async fn run_command(command: &mut Command, label: &str, seconds: u64) -> Result<Output, String> {
    command.env_clear().kill_on_drop(true);
    for key in ["PATH", "HOME", "TMPDIR", "XDG_CACHE_HOME"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(seconds), command.output())
        .await
        .map_err(|_| format!("timeout: {label} exceeded {seconds}s"))?
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                format!("unavailable: {label} executable was not found")
            }
            _ => format!("spawn_failed: {label}: {error}"),
        })?;
    if !result.status.success() {
        let log = if result.stderr.is_empty() {
            &result.stdout
        } else {
            &result.stderr
        };
        let tail = &log[log.len().saturating_sub(4000)..];
        return Err(format!(
            "{label} failed ({}): {}",
            result.status,
            String::from_utf8_lossy(tail)
        ));
    }
    Ok(result)
}

pub async fn render(args: &Value) -> Result<Value, String> {
    let args: RenderArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("invalid_argument: {error}"))?;
    checked_path(&args.composition_path, "html", "composition_path")?;
    checked_path(&args.output_path, "mp4", "output_path")?;

    let composition = fs::canonicalize(&args.composition_path)
        .await
        .map_err(|error| format!("invalid composition_path: {error}"))?;
    if !fs::metadata(&composition)
        .await
        .is_ok_and(|meta| meta.is_file())
    {
        return Err("invalid_argument: composition_path must identify a regular file".into());
    }
    let (Some(project), Some(file)) = (composition.parent(), composition.file_name()) else {
        return Err("invalid_argument: composition_path must identify an HTML file".into());
    };
    let (Some(parent), Some(output_name)) =
        (args.output_path.parent(), args.output_path.file_name())
    else {
        return Err("invalid_argument: output_path must identify an MP4 file".into());
    };
    let parent = fs::canonicalize(parent)
        .await
        .map_err(|error| format!("invalid output directory: {error}"))?;
    let output_path = parent.join(output_name);
    match fs::symlink_metadata(&output_path).await {
        Ok(_) => return Err("output_exists: choose a new output_path".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("invalid output_path: {error}")),
    }

    // Publish only verified files. A hard link in the same filesystem makes
    // publication atomic and refuses overwrites even if another call wins.
    let staging = tempfile::Builder::new()
        .prefix(".rdr-hyperframes-")
        .tempdir_in(&parent)
        .map_err(|error| format!("cannot stage output: {error}"))?;
    let staged = staging.path().join("render.mp4");
    let mut renderer = Command::new(executable());
    renderer
        .current_dir(project)
        .arg("render")
        .arg(project)
        .arg("--composition")
        .arg(Path::new(".").join(file))
        .args([
            "--format",
            "mp4",
            "--quality",
            args.preset.quality(),
            "--output",
        ])
        .arg(&staged)
        .env("HYPERFRAMES_NO_TELEMETRY", "1")
        .env("HYPERFRAMES_NO_UPDATE_CHECK", "1");
    if let Some(browser) = std::env::var_os("PUPPETEER_EXECUTABLE_PATH") {
        renderer.env("PUPPETEER_EXECUTABLE_PATH", browser);
    } else if Path::new("/usr/bin/chromium").is_file() {
        renderer.env("PUPPETEER_EXECUTABLE_PATH", "/usr/bin/chromium");
    }
    run_command(&mut renderer, "HyperFrames", 300).await?;

    let info = run_command(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_type:format=duration",
                "-of",
                "json",
            ])
            .arg(&staged),
        "ffprobe",
        15,
    )
    .await?;
    let probe: Value = serde_json::from_slice(&info.stdout)
        .map_err(|error| format!("invalid ffprobe output: {error}"))?;
    if probe
        .pointer("/streams/0/codec_type")
        .and_then(Value::as_str)
        != Some("video")
    {
        return Err("verification_failed: rendered file has no video stream".into());
    }
    let duration = probe
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or("verification_failed: rendered file has no valid duration")?;
    fs::hard_link(&staged, &output_path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => "output_exists: choose a new output_path".into(),
            _ => format!("cannot publish output: {error}"),
        })?;
    Ok(json!({
        "output_path": output_path,
        "duration_seconds": duration,
        "preset": args.preset.quality()
    }))
}
