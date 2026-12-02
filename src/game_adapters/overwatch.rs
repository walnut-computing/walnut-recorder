use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::GameAdapter;

pub(super) struct OverwatchAdapter {
    settings_path: Option<PathBuf>,
}

impl OverwatchAdapter {
    pub(super) fn new(documents: Option<PathBuf>) -> Self {
        Self {
            settings_path: documents.map(|path| path.join("Overwatch/Settings/Settings_v0.ini")),
        }
    }

    pub(super) fn matches(executable: &Path) -> bool {
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("Overwatch.exe"))
    }
}

impl GameAdapter for OverwatchAdapter {
    fn id(&self) -> &str {
        "overwatch"
    }

    fn read_settings(&self) -> Option<Value> {
        let settings = fs::read_to_string(self.settings_path.as_ref()?).ok()?;
        parse_settings(&settings)
    }
}

enum FieldType {
    Unsigned,
    Decimal,
    Toggle,
    Text,
}

impl FieldType {
    fn parse(&self, value: &str) -> Option<Value> {
        match self {
            Self::Unsigned => value.parse::<u32>().ok().map(Value::from),
            Self::Decimal => value
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(Value::from),
            Self::Toggle => match value {
                "0" => Some(Value::Bool(false)),
                "1" => Some(Value::Bool(true)),
                _ => None,
            },
            Self::Text => (!value.is_empty()).then(|| Value::from(value)),
        }
    }
}

use FieldType::{Decimal, Text, Toggle, Unsigned};

type Field = (&'static str, &'static str, FieldType);

const VIDEO: &[Field] = &[
    ("HorizontalFOV", "horizontal_fov_degrees", Decimal),
    ("WindowMode", "window_mode", Unsigned),
    ("FullScreenWidth", "fullscreen_width", Unsigned),
    ("FullScreenHeight", "fullscreen_height", Unsigned),
    ("FullScreenRefresh", "fullscreen_refresh_hz", Unsigned),
    ("WindowedWidth", "windowed_width", Unsigned),
    ("WindowedHeight", "windowed_height", Unsigned),
    ("WindowedRefresh", "windowed_refresh_hz", Unsigned),
    ("GFXPresetLevel", "graphics_preset", Unsigned),
    ("PhysicsQuality", "physics_quality", Unsigned),
    ("ReflexMode", "reflex_mode", Unsigned),
    ("ShowFPS", "show_fps", Toggle),
    ("FrameRateCap", "frame_rate_cap", Unsigned),
    ("UseCustomFrameRates", "use_custom_frame_rates", Toggle),
    ("VerticalSyncEnabled", "vsync", Toggle),
    ("DynamicRenderScale", "dynamic_render_scale", Toggle),
    ("UseCustomWorldScale", "use_custom_render_scale", Toggle),
    ("MinWorldScale", "min_render_scale_percent", Decimal),
    ("MaxWorldScale", "max_render_scale_percent", Decimal),
    ("BroadcastMarginLeft", "broadcast_margin_left", Decimal),
    ("BroadcastMarginRight", "broadcast_margin_right", Decimal),
    ("BroadcastMarginTop", "broadcast_margin_top", Decimal),
    ("BroadcastMarginBottom", "broadcast_margin_bottom", Decimal),
];

const GPU: &[Field] = &[
    ("GPUName", "name", Text),
    ("GPUVenderID", "vendor_id", Unsigned),
    ("GPUDeviceID", "device_id", Unsigned),
];

const AUDIO: &[Field] = &[
    ("AudioMix", "mix", Unsigned),
    ("DolbyAtmosHeadphone", "dolby_atmos_headphone", Toggle),
];

fn parse_settings(settings: &str) -> Option<Value> {
    let mut video = Map::new();
    let mut gpu = Map::new();
    let mut audio = Map::new();
    let mut section = String::new();
    for line in settings
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
    {
        if let Some(header) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            section = header.trim().to_ascii_lowercase();
            continue;
        }
        let (fields, values) = match section.as_str() {
            "render.13" => (VIDEO, &mut video),
            "gpu.5" | "gpu.6" => (GPU, &mut gpu),
            "sound.3" => (AUDIO, &mut audio),
            _ => continue,
        };
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let Some((_, name, kind)) = fields
            .iter()
            .find(|(ini_key, _, _)| key.trim().eq_ignore_ascii_case(ini_key))
        else {
            continue;
        };
        let raw = raw.trim();
        let value = raw
            .strip_prefix('"')
            .and_then(|raw| raw.strip_suffix('"'))
            .unwrap_or(raw);
        if let Some(value) = kind.parse(value) {
            values.insert((*name).into(), value);
        }
    }

    for (width, height, ratio) in [
        (
            "fullscreen_width",
            "fullscreen_height",
            "fullscreen_aspect_ratio",
        ),
        ("windowed_width", "windowed_height", "windowed_aspect_ratio"),
    ] {
        if let (Some(width), Some(height)) = (
            video.get(width).and_then(Value::as_f64),
            video.get(height).and_then(Value::as_f64),
        ) && width > 0.0
            && height > 0.0
        {
            video.insert(ratio.into(), Value::from(width / height));
        }
    }

    let mut result = Map::new();
    for (name, fields) in [("video", video), ("gpu", gpu), ("audio", audio)] {
        if !fields.is_empty() {
            result.insert(name.into(), Value::Object(fields));
        }
    }
    if result.is_empty() {
        return None;
    }
    result.insert("source".into(), Value::from("game_config"));
    Some(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::parse_settings;
    use serde_json::json;

    #[test]
    fn parses_values_from_the_expected_sections() {
        let config = concat!(
            "\u{feff}[MovieExport.1]\r\nFPS = \"60\"\r\n",
            "[Render.13]\r\nHorizontalFOV = \"99.000000\"\r\n",
            "FullScreenWidth =1920\r\nFullScreenHeight =1080\r\nFullScreenRefresh = 280\r\n",
            "FrameRateCap = \"300\"\r\nDynamicRenderScale = 0\r\nBroadcastMarginTop = 0.45\r\n",
            "[GPU.6]\r\nGPUName = \"NVIDIA GeForce RTX 3060\"\r\nGPUVenderID = \"4318\"\r\n",
            "[Sound.3]\r\nAudioMix = \"3\"\r\nDolbyAtmosHeadphone = \"1\"\r\n",
        );

        assert_eq!(
            parse_settings(config),
            Some(json!({
                "source": "game_config",
                "video": {
                    "horizontal_fov_degrees": 99.0,
                    "fullscreen_width": 1920,
                    "fullscreen_height": 1080,
                    "fullscreen_aspect_ratio": 16.0 / 9.0,
                    "fullscreen_refresh_hz": 280,
                    "frame_rate_cap": 300,
                    "dynamic_render_scale": false,
                    "broadcast_margin_top": 0.45,
                },
                "gpu": {"name": "NVIDIA GeForce RTX 3060", "vendor_id": 4318},
                "audio": {"mix": 3, "dolby_atmos_headphone": true},
            }))
        );
    }

    #[test]
    fn omits_unavailable_and_invalid_values() {
        assert_eq!(parse_settings("[Input.1]\nHighTickInput = 1"), None);
        assert_eq!(
            parse_settings(
                "[render.13]\nwindowmode = 1\nHorizontalFOV = NaN\nFrameRateCap = invalid\n[Other.1]\nFrameRateCap = 60"
            ),
            Some(json!({"source": "game_config", "video": {"window_mode": 1}}))
        );
    }
}
