use serde_json::{Map, Value};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::GameAdapter;

#[derive(Clone, Copy)]
enum Format {
    Ini,
    Quoted,
    Wow,
    Json,
}

struct Profile {
    id: &'static str,
    config: &'static str,
    format: Format,
    fields: &'static [Field],
}

fn profile(executable: &Path) -> Option<Profile> {
    use Format::*;
    let profile = match executable
        .file_name()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "starcraft.exe" => (
            "starcraft",
            "StarCraft/CSettings.json",
            Json,
            STARCRAFT_JSON,
        ),
        "sc2.exe" | "sc2_x64.exe" => ("starcraft2", "StarCraft II/Variables.txt", Ini, SC2),
        "heroesofthestorm.exe" | "heroesofthestorm_x64.exe" => (
            "heroes_of_the_storm",
            "Heroes of the Storm/Variables.txt",
            Ini,
            SC2,
        ),
        "warcraft iii.exe" => (
            "warcraft3",
            "Warcraft III/War3Preferences.txt",
            Ini,
            WARCRAFT3,
        ),
        "wow.exe" | "wow-64.exe" => ("world_of_warcraft", "WTF/Config.wtf", Wow, WOW),
        "wowclassic.exe" => ("world_of_warcraft_classic", "WTF/Config.wtf", Wow, WOW),
        "d2r.exe" => (
            "diablo2_resurrected",
            "Diablo II Resurrected/Settings.json",
            Json,
            DIABLO2,
        ),
        "diablo iii.exe" | "diablo iii64.exe" => {
            ("diablo3", "Diablo III/D3Prefs.txt", Quoted, DIABLO)
        }
        "diablo iv.exe" => ("diablo4", "Diablo IV/LocalPrefs.txt", Quoted, DIABLO),
        "diabloimmortal.exe" => (
            "diablo_immortal",
            "LocalData/BaseUserPresets.ini",
            Ini,
            IMMORTAL,
        ),
        _ => return None,
    };
    Some(Profile {
        id: profile.0,
        config: profile.1,
        format: profile.2,
        fields: profile.3,
    })
}

#[cfg(test)]
fn adapter_id(executable: &Path) -> Option<&'static str> {
    profile(executable).map(|profile| profile.id)
}

pub(super) fn for_executable(
    executable: &Path,
    documents: impl FnOnce() -> Option<PathBuf>,
) -> Option<Box<dyn GameAdapter>> {
    let profile = profile(executable)?;
    let path = match profile.id {
        "world_of_warcraft" | "world_of_warcraft_classic" => {
            executable.parent().map(|base| base.join(profile.config))
        }
        "diablo2_resurrected" => saved_games_folder().map(|base| base.join(profile.config)),
        "diablo_immortal" => executable
            .ancestors()
            .skip(1)
            .take(6)
            .map(|base| base.join(profile.config))
            .find(|candidate| candidate.is_file()),
        _ => documents().map(|base| base.join(profile.config)),
    };
    Some(Box::new(BlizzardAdapter { profile, path }))
}

struct BlizzardAdapter {
    profile: Profile,
    path: Option<PathBuf>,
}

impl GameAdapter for BlizzardAdapter {
    fn id(&self) -> &str {
        self.profile.id
    }

    fn read_settings(&self) -> Option<Value> {
        let mut result = Map::new();
        if self.profile.id == "starcraft" {
            read_starcraft_registry(&mut result);
        }
        if let Some(text) = self.path.as_deref().and_then(read_text) {
            parse_config(&self.profile, &text, &mut result);
        }
        if result.is_empty() {
            return None;
        }
        let source = match self.profile.id {
            "diablo_immortal" => "game_graphics_preset",
            _ => "game_config",
        };
        result.insert("source".into(), Value::from(source));
        Some(Value::Object(result))
    }
}

fn read_text(path: &Path) -> Option<String> {
    const MAX_CONFIG_BYTES: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

enum Kind {
    Number,
    Positive,
    Toggle,
    Mode,
    Resolution,
    GraphicsApi,
}
use Kind::{GraphicsApi, Mode, Number, Positive, Resolution, Toggle};
type Field = (&'static str, &'static str, &'static str, &'static str, Kind);

impl Kind {
    fn parse(&self, value: &str) -> Option<Value> {
        match self {
            Number => value.parse::<i64>().ok().map(Value::from).or_else(|| {
                let number = value.parse::<f64>().ok()?;
                number.is_finite().then(|| Value::from(number))
            }),
            Positive => {
                let number = value.parse::<u32>().ok()?;
                (number > 0).then(|| Value::from(number))
            }
            Toggle => match value.to_ascii_lowercase().as_str() {
                "1" | "true" => Some(Value::Bool(true)),
                "0" | "false" => Some(Value::Bool(false)),
                _ => None,
            },
            Mode => value.parse::<u32>().ok().map(Value::from).or_else(|| {
                let name = value.to_ascii_lowercase();
                matches!(
                    name.as_str(),
                    "fullscreen" | "windowed" | "windowedfullscreen" | "borderless"
                )
                .then(|| Value::from(name))
            }),
            Resolution => {
                let (width, height) = value.split_once(['x', 'X'])?;
                let width = width.trim().parse::<u32>().ok()?;
                let height = height.trim().parse::<u32>().ok()?;
                (width > 0 && height > 0)
                    .then(|| serde_json::json!({"width": width, "height": height}))
            }
            GraphicsApi => {
                let api = value.to_ascii_lowercase();
                matches!(
                    api.as_str(),
                    "d3d11" | "d3d11_legacy" | "d3d12" | "vulkan" | "opengl" | "metal"
                )
                .then(|| Value::from(api))
            }
        }
    }
}

fn add_value(result: &mut Map<String, Value>, field: &Field, value: &str) {
    let (_, _, category, name, kind) = field;
    if let Some(value) = kind.parse(value)
        && let Value::Object(fields) = result
            .entry(*category)
            .or_insert_with(|| Value::Object(Map::new()))
    {
        fields.insert((*name).into(), value);
    }
}

fn parse_config(profile: &Profile, text: &str, result: &mut Map<String, Value>) {
    let text = text.trim_start_matches('\u{feff}');
    if matches!(profile.format, Format::Json) {
        if let Ok(config) = serde_json::from_str::<Map<String, Value>>(text) {
            for field in profile.fields {
                if let Some(value) = config.get(field.1) {
                    if let Some(value) = value.as_str() {
                        add_value(result, field, value);
                    } else if value.is_number() || value.is_boolean() {
                        add_value(result, field, &value.to_string());
                    }
                }
            }
        }
        return;
    }

    let mut section = "";
    for line in text.lines().map(str::trim) {
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            section = name.trim();
            continue;
        }
        let pair = match profile.format {
            Format::Ini => line.split_once('='),
            Format::Quoted => line.split_once(char::is_whitespace),
            Format::Wow => line
                .strip_prefix("SET ")
                .and_then(|line| line.split_once(char::is_whitespace)),
            Format::Json => unreachable!(),
        };
        let Some((key, value)) = pair else {
            continue;
        };
        if let Some(field) = profile.fields.iter().find(|field| {
            field.0.eq_ignore_ascii_case(section) && field.1.eq_ignore_ascii_case(key.trim())
        }) {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            add_value(result, field, value);
        }
    }
}

#[cfg(windows)]
fn read_starcraft_registry(result: &mut Map<String, Value>) {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::{PCWSTR, w};

    const FIELDS: &[Field] = &[
        ("", "MouseSensitivity", "input", "mouse_sensitivity", Number),
        ("", "kscroll", "input", "keyboard_scroll_speed", Number),
        ("", "mscroll", "input", "mouse_scroll_speed", Number),
        ("", "FPSLimit", "video", "frame_rate_cap", Number),
        ("", "VSync", "video", "vsync", Toggle),
        ("", "WindowMode", "video", "window_mode", Mode),
        ("", "Gamma", "video", "gamma", Number),
        ("", "music", "audio", "music_volume", Number),
        ("", "sfx", "audio", "effects_volume", Number),
    ];
    for field in FIELDS {
        let key: Vec<_> = field.1.encode_utf16().chain([0]).collect();
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Blizzard Entertainment\\Starcraft"),
                PCWSTR(key.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut size),
            )
        };
        if status.is_ok() {
            add_value(result, field, &value.to_string());
        }
    }
}

#[cfg(not(windows))]
fn read_starcraft_registry(_: &mut Map<String, Value>) {}

#[cfg(windows)]
fn saved_games_folder() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_SavedGames, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_SavedGames, KF_FLAG_DEFAULT, None).ok()?;
        let folder = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Some(folder)
    }
}

#[cfg(not(windows))]
fn saved_games_folder() -> Option<PathBuf> {
    None
}

const STARCRAFT_JSON: &[Field] = &[("", "useKrVariant", "video", "korean_variant", Toggle)];

const SC2: &[Field] = &[
    ("", "width", "video", "width", Positive),
    ("", "height", "video", "height", Positive),
    ("", "displaymode", "video", "window_mode", Mode),
    ("", "refreshrate", "video", "refresh_hz", Positive),
    ("", "frameratecap", "video", "frame_rate_cap", Positive),
    ("", "vsync", "video", "vsync", Toggle),
    (
        "",
        "GraphicsOptionShaderDetail",
        "video",
        "shader_quality",
        Number,
    ),
    (
        "",
        "GraphicsOptionShadowQuality",
        "video",
        "shadow_quality",
        Number,
    ),
    ("", "texQualityLevel", "video", "texture_quality", Number),
    ("", "camerafollow", "input", "camera_follow", Toggle),
    ("", "mouseSensitivity", "input", "mouse_sensitivity", Number),
    (
        "",
        "mouseOverrideSensitivityEnabled",
        "input",
        "mouse_sensitivity_enabled",
        Toggle,
    ),
    (
        "",
        "mousescrollspeed",
        "input",
        "mouse_scroll_speed",
        Number,
    ),
    (
        "",
        "keyboardscrollspeed",
        "input",
        "keyboard_scroll_speed",
        Number,
    ),
    ("", "mastervolume", "audio", "master_volume", Number),
    ("", "musicvolume", "audio", "music_volume", Number),
    ("", "soundchannels", "audio", "channels", Positive),
    ("", "soundeffectsvolume", "audio", "effects_volume", Number),
];

const WARCRAFT3: &[Field] = &[
    ("Video", "reswidth", "video", "width", Positive),
    ("Video", "resheight", "video", "height", Positive),
    ("Video", "refreshrate", "video", "refresh_hz", Positive),
    ("Video", "windowmode", "video", "window_mode", Mode),
    ("Video", "maxfps", "video", "frame_rate_cap", Positive),
    (
        "Video",
        "backgroundmaxfps",
        "video",
        "background_frame_rate_cap",
        Positive,
    ),
    ("Video", "vsync", "video", "vsync", Toggle),
    ("Video", "texquality", "video", "texture_quality", Number),
    ("Video", "shadowquality", "video", "shadow_quality", Number),
    (
        "Input",
        "mousescroll",
        "input",
        "mouse_scroll_speed",
        Number,
    ),
    (
        "Input",
        "keyscroll",
        "input",
        "keyboard_scroll_speed",
        Number,
    ),
    (
        "Input",
        "reducemouselag",
        "input",
        "reduce_mouse_lag",
        Toggle,
    ),
    (
        "Input",
        "confinemousecursor",
        "input",
        "confine_cursor_mode",
        Mode,
    ),
    ("Sound", "musicvolume", "audio", "music_volume", Number),
    ("Sound", "sfxvolume", "audio", "effects_volume", Number),
    (
        "Sound",
        "outputspeakermode",
        "audio",
        "speaker_mode",
        Number,
    ),
];

const WOW: &[Field] = &[
    ("", "gxApi", "video", "graphics_api", GraphicsApi),
    ("", "gxResolution", "video", "resolution", Resolution),
    ("", "gxRefresh", "video", "refresh_hz", Positive),
    ("", "gxWindow", "video", "windowed", Toggle),
    ("", "gxMaximize", "video", "maximized", Toggle),
    ("", "gxVSync", "video", "vsync", Toggle),
    ("", "maxFPS", "video", "frame_rate_cap", Positive),
    ("", "useMaxFPS", "video", "frame_rate_cap_enabled", Toggle),
    (
        "",
        "maxFPSBk",
        "video",
        "background_frame_rate_cap",
        Positive,
    ),
    ("", "graphicsQuality", "video", "graphics_quality", Number),
    (
        "",
        "graphicsTextureResolution",
        "video",
        "texture_quality",
        Number,
    ),
    (
        "",
        "graphicsShadowQuality",
        "video",
        "shadow_quality",
        Number,
    ),
    ("", "RenderScale", "video", "render_scale", Number),
    ("", "mouseSpeed", "input", "mouse_speed", Number),
    ("", "RawMouseEnable", "input", "raw_mouse_input", Toggle),
    (
        "",
        "cameraDistanceMaxZoomFactor",
        "input",
        "camera_max_zoom_factor",
        Number,
    ),
    ("", "Sound_MasterVolume", "audio", "master_volume", Number),
    ("", "Sound_MusicVolume", "audio", "music_volume", Number),
    ("", "Sound_SFXVolume", "audio", "effects_volume", Number),
    (
        "",
        "Sound_AmbienceVolume",
        "audio",
        "ambience_volume",
        Number,
    ),
];

const DIABLO2: &[Field] = &[
    (
        "",
        "Screen Resolution (Windowed)",
        "video",
        "windowed_resolution",
        Resolution,
    ),
    ("", "Window Mode", "video", "window_mode", Mode),
    ("", "VSync", "video", "vsync", Toggle),
    ("", "Framerate Cap", "video", "frame_rate_cap", Positive),
    (
        "",
        "Framerate Target",
        "video",
        "frame_rate_target",
        Positive,
    ),
    (
        "",
        "Resolution Scale",
        "video",
        "render_scale_percent",
        Number,
    ),
    (
        "",
        "Dynamic Resolution Scaling",
        "video",
        "dynamic_render_scale",
        Toggle,
    ),
    ("", "NVIDIA DLSS", "video", "dlss_mode", Mode),
    ("", "Graphic Presets", "video", "graphics_quality", Number),
    ("", "Texture Quality", "video", "texture_quality", Number),
    ("", "Shadow Quality", "video", "shadow_quality", Number),
    ("", "Confine Cursor", "input", "confine_cursor", Toggle),
    (
        "",
        "Controller Cursor Speed",
        "input",
        "controller_cursor_speed",
        Number,
    ),
    ("", "Master Volume", "audio", "master_volume", Number),
    ("", "Music Volume", "audio", "music_volume", Number),
    ("", "Advanced Audio Preset", "audio", "mix", Number),
];

const DIABLO: &[Field] = &[
    ("", "DisplayModeWidth", "video", "width", Positive),
    ("", "DisplayModeHeight", "video", "height", Positive),
    (
        "",
        "DisplayModeWinWidth",
        "video",
        "windowed_width",
        Positive,
    ),
    (
        "",
        "DisplayModeWinHeight",
        "video",
        "windowed_height",
        Positive,
    ),
    (
        "",
        "DisplayModeRefreshRate",
        "video",
        "refresh_hz",
        Positive,
    ),
    ("", "DisplayModeWindowMode", "video", "window_mode", Mode),
    ("", "Vsync", "video", "vsync", Toggle),
    (
        "",
        "LimitForegroundFPS",
        "video",
        "frame_rate_cap_enabled",
        Toggle,
    ),
    ("", "MaxForegroundFPS", "video", "frame_rate_cap", Positive),
    (
        "",
        "LimitBackgroundFPS",
        "video",
        "background_frame_rate_cap_enabled",
        Toggle,
    ),
    (
        "",
        "MaxBackgroundFPS",
        "video",
        "background_frame_rate_cap",
        Positive,
    ),
    ("", "QualityPreset", "video", "graphics_quality", Number),
    ("", "TextureQuality", "video", "texture_quality", Number),
    ("", "ShadowQuality", "video", "shadow_quality", Number),
    ("", "RenderResolutionScale", "video", "render_scale", Number),
    (
        "",
        "ResolutionScaling",
        "video",
        "resolution_scaling_mode",
        Mode,
    ),
    ("", "DLSS", "video", "dlss_mode", Mode),
    ("", "DLSSG", "video", "dlss_frame_generation_mode", Mode),
    ("", "Reflex", "video", "reflex_mode", Mode),
    ("", "Raytracing", "video", "ray_tracing", Toggle),
    ("", "PCIVendor", "gpu", "vendor_id", Positive),
    ("", "PCIDevice", "gpu", "device_id", Positive),
    (
        "",
        "LockCursorInFullscreenWindowed",
        "input",
        "confine_cursor",
        Toggle,
    ),
    ("", "MasterVolume", "audio", "master_volume", Number),
    ("", "MusicVolume", "audio", "music_volume", Number),
    ("", "EffectVolume", "audio", "effects_volume", Number),
    ("", "SpeakerMode", "audio", "speaker_mode", Number),
];

const IMMORTAL: &[Field] = &[
    (
        "Graphics",
        "HighFrameRate",
        "video",
        "high_frame_rate",
        Toggle,
    ),
    ("Graphics", "Vsync", "video", "vsync", Toggle),
    ("Graphics", "FSR", "video", "fsr_mode", Mode),
    (
        "Graphics",
        "GraphyLevel",
        "video",
        "graphics_quality",
        Number,
    ),
    (
        "Graphics",
        "ShadowQuality",
        "video",
        "shadow_quality",
        Number,
    ),
    ("Graphics", "WaterQuality", "video", "water_quality", Number),
    (
        "Graphics",
        "AntiAliasing",
        "video",
        "anti_aliasing_mode",
        Mode,
    ),
    (
        "Graphics",
        "GlobalIllumination",
        "video",
        "global_illumination",
        Toggle,
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(executable: &str, text: &str) -> Value {
        let mut result = Map::new();
        parse_config(&profile(Path::new(executable)).unwrap(), text, &mut result);
        Value::Object(result)
    }

    #[test]
    fn identifies_executable_names_without_matching_launchers() {
        assert_eq!(adapter_id(Path::new("SC2_X64.EXE")), Some("starcraft2"));
        assert_eq!(
            adapter_id(Path::new("HeroesOfTheStorm_x64.exe")),
            Some("heroes_of_the_storm")
        );
        assert_eq!(adapter_id(Path::new("Diablo IV Launcher.exe")), None);
        assert!(
            for_executable(Path::new("WowClassic.exe"), || panic!(
                "should use executable folder"
            ))
            .is_some()
        );
    }

    #[test]
    fn reads_only_supported_keys_in_the_matching_section_and_format() {
        assert_eq!(
            parse(
                "Warcraft III.exe",
                "[Input]\nmousescroll=49\nreswidth=999\n[Video]\nreswidth=1920\nvsync=0"
            ),
            json!({"input": {"mouse_scroll_speed": 49}, "video": {"vsync": false, "width": 1920}})
        );
        assert_eq!(
            parse(
                "Wow.exe",
                "SET mouseSpeed \"1.25\"\nSET gxApi \"D3D12\"\nSET agentUID \"ignore\"\nSET maxFPS \"bad\"\n"
            ),
            json!({"input": {"mouse_speed": 1.25}, "video": {"graphics_api": "d3d12"}})
        );
        assert_eq!(
            parse(
                "Diablo IV.exe",
                "DisplayModeWidth \"1920\"\nDisplayModeRefreshRate \"-1\"\nPCIVendor \"4318\"\nMasterVolume \"0.500000\"\nVoiceInputDevice1 \"ignore\"\n"
            ),
            json!({"audio": {"master_volume": 0.5}, "gpu": {"vendor_id": 4318}, "video": {"width": 1920}})
        );
        assert_eq!(
            parse(
                "D2R.exe",
                r#"{"Screen Resolution (Windowed)":"1600x900","VSync":1,"Aux Battle.net":"ignore","Controller Cursor Speed":2450}"#
            ),
            json!({"input": {"controller_cursor_speed": 2450}, "video": {"vsync": true, "windowed_resolution": {"width": 1600,"height": 900}}})
        );
    }
}
