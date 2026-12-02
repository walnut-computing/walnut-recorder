use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::GameAdapter;

type Settings = Map<String, Value>;
type Parser = fn(&str, &mut Settings);

struct ConfigFile {
    path: PathBuf,
    parse: Parser,
}

struct FileAdapter {
    id: &'static str,
    files: Vec<ConfigFile>,
}

impl FileAdapter {
    fn new(id: &'static str) -> Self {
        Self {
            id,
            files: Vec::new(),
        }
    }

    fn add(&mut self, path: Option<PathBuf>, parse: Parser) {
        if let Some(path) = path {
            self.files.push(ConfigFile { path, parse });
        }
    }
}

impl GameAdapter for FileAdapter {
    fn id(&self) -> &str {
        self.id
    }

    fn read_settings(&self) -> Option<Value> {
        let mut settings = Settings::new();
        for file in &self.files {
            if let Some(text) = read_config(&file.path) {
                (file.parse)(&text, &mut settings);
            }
        }
        if settings.is_empty() {
            return None;
        }
        settings.insert("source".into(), Value::from("game_config"));
        Some(Value::Object(settings))
    }
}

fn read_config(path: &Path) -> Option<String> {
    const MAX_BYTES: u64 = 1024 * 1024;
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_BYTES).then_some(text)
}

fn named_folder(var: &str, suffix: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join(suffix))
}

fn has_component(path: &Path, names: &[&str]) -> bool {
    path.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|part| names.iter().any(|name| part.eq_ignore_ascii_case(name)))
    })
}

pub(super) fn for_executable(
    executable: &Path,
    documents: impl FnOnce() -> Option<PathBuf>,
) -> Option<Box<dyn GameAdapter>> {
    let exe = executable.file_name()?.to_str()?.to_ascii_lowercase();
    let adapter = match exe.as_str() {
        "league of legends.exe" => {
            let mut adapter = FileAdapter::new("league_of_legends");
            let root = executable
                .parent()
                .filter(|path| has_component(path, &["Game"]))
                .and_then(Path::parent);
            adapter.add(root.map(|path| path.join("Config/game.cfg")), parse_league);
            adapter
        }
        "tslgame.exe" | "tslgame_zk.exe" => {
            let mut adapter = FileAdapter::new("pubg");
            adapter.add(
                named_folder(
                    "LOCALAPPDATA",
                    "TslGame/Saved/Config/WindowsNoEditor/GameUserSettings.ini",
                ),
                parse_pubg,
            );
            adapter
        }
        "valorant-win64-shipping.exe" => {
            let mut adapter = FileAdapter::new("valorant");
            let root = named_folder("LOCALAPPDATA", "VALORANT/Saved/Config");
            adapter.add(root.as_deref().and_then(valorant_config), parse_valorant);
            adapter
        }
        "fortniteclient-win64-shipping.exe" => {
            let mut adapter = FileAdapter::new("fortnite");
            adapter.add(
                named_folder(
                    "LOCALAPPDATA",
                    "FortniteGame/Saved/Config/WindowsClient/GameUserSettings.ini",
                ),
                parse_fortnite,
            );
            adapter
        }
        "client-win64-shipping.exe"
            if has_component(executable, &["Wuthering Waves Game", "Wuthering Waves"]) =>
        {
            let mut adapter = FileAdapter::new("wuthering_waves");
            let root = executable
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent);
            adapter.add(
                root.map(|path| path.join("Saved/Config/WindowsNoEditor/GameUserSettings.ini")),
                parse_wuthering_waves,
            );
            adapter
        }
        "pathofexile.exe"
        | "pathofexile_x64.exe"
        | "pathofexile_kg.exe"
        | "pathofexile_x64_kg.exe"
        | "pathofexilesteam.exe"
        | "pathofexile_x64steam.exe" => {
            let is_sequel = has_component(executable, &["Path of Exile 2", "Path of Exile2"]);
            let (id, path) = if is_sequel {
                (
                    "path_of_exile_2",
                    "My Games/Path of Exile 2/poe2_production_Config.ini",
                )
            } else {
                (
                    "path_of_exile",
                    "My Games/Path of Exile/production_Config.ini",
                )
            };
            let mut adapter = FileAdapter::new(id);
            adapter.add(
                documents().map(|path_root| path_root.join(path)),
                parse_exile,
            );
            adapter
        }
        "robloxplayerbeta.exe" => {
            let mut adapter = FileAdapter::new("roblox");
            adapter.add(
                named_folder("LOCALAPPDATA", "Roblox/GlobalBasicSettings_13.xml"),
                parse_roblox,
            );
            adapter
        }
        "javaw.exe" | "java.exe"
            if has_component(
                executable,
                &[".minecraft", "Minecraft Launcher", "Minecraft"],
            ) =>
        {
            let mut adapter = FileAdapter::new("minecraft_java");
            let bundled_options = executable
                .ancestors()
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("Minecraft Launcher"))
                })
                .map(|path| path.join(".minecraft/options.txt"));
            let path = bundled_options
                .filter(|path| path.is_file())
                .or_else(|| named_folder("APPDATA", ".minecraft/options.txt"));
            adapter.add(path, parse_minecraft);
            adapter
        }
        "r5apex.exe" | "r5apex_dx12.exe" => {
            let mut adapter = FileAdapter::new("apex_legends");
            if let Some(root) = saved_games_folder() {
                let local = root.join("Respawn/Apex/local");
                adapter.add(Some(local.join("settings.cfg")), parse_apex_input);
                adapter.add(Some(local.join("videoconfig.txt")), parse_apex_video);
            }
            adapter
        }
        "rustclient.exe" => {
            let mut adapter = FileAdapter::new("rust");
            adapter.add(
                executable.parent().map(|path| path.join("cfg/client.cfg")),
                parse_rust,
            );
            adapter
        }
        "left4dead2.exe" => {
            let mut adapter = FileAdapter::new("left_4_dead_2");
            if let Some(root) = executable.parent() {
                let config = root.join("left4dead2/cfg");
                adapter.add(Some(config.join("config.cfg")), parse_l4d2_input);
                adapter.add(Some(config.join("video.txt")), parse_l4d2_video);
            }
            adapter
        }
        "monsterhunterrise.exe" | "monsterhunterwilds.exe" => {
            let (id, parser): (&str, Parser) = if exe == "monsterhunterrise.exe" {
                ("monster_hunter_rise", parse_monster_hunter_rise)
            } else {
                ("monster_hunter_wilds", parse_monster_hunter_wilds)
            };
            let mut adapter = FileAdapter::new(id);
            adapter.add(
                executable.parent().map(|path| path.join("config.ini")),
                parser,
            );
            adapter
        }
        _ => return None,
    };
    Some(Box::new(adapter))
}

#[cfg(windows)]
fn saved_games_folder() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_SavedGames, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    unsafe {
        let result = SHGetKnownFolderPath(&FOLDERID_SavedGames, KF_FLAG_DEFAULT, None).ok()?;
        let path = PathBuf::from(OsString::from_wide(result.as_wide()));
        CoTaskMemFree(Some(result.0.cast()));
        Some(path)
    }
}

#[cfg(not(windows))]
fn saved_games_folder() -> Option<PathBuf> {
    None
}

fn valorant_config(root: &Path) -> Option<PathBuf> {
    let config = |folder: &Path| {
        ["Windows", "WindowsClient"]
            .into_iter()
            .map(|os| folder.join(os).join("GameUserSettings.ini"))
            .find(|path| path.is_file())
    };

    if let Some(path) = config(root) {
        return Some(path);
    }
    let mut profiles = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| config(&entry.path()));
    let path = profiles.next()?;
    // A local account directory alone does not identify the current game account.
    profiles.next().is_none().then_some(path)
}

#[derive(Clone, Copy)]
enum Kind {
    Integer,
    Float,
    Boolean,
    Choice(&'static [&'static str]),
}

impl Kind {
    fn parse(self, value: &str) -> Option<Value> {
        let value = value.trim().trim_matches('"');
        match self {
            Self::Integer => value.parse::<i32>().ok().map(Value::from),
            Self::Float => value
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .map(Value::from),
            Self::Boolean if value == "1" || value.eq_ignore_ascii_case("true") => {
                Some(Value::Bool(true))
            }
            Self::Boolean if value == "0" || value.eq_ignore_ascii_case("false") => {
                Some(Value::Bool(false))
            }
            Self::Boolean => None,
            Self::Choice(choices) => choices
                .iter()
                .find(|choice| choice.eq_ignore_ascii_case(value))
                .map(|choice| Value::from(*choice)),
        }
    }
}

use Kind::{Boolean, Choice, Float, Integer};
type Field = (&'static str, &'static str, Kind);

fn store(settings: &mut Settings, group: &str, key: &str, value: Value) {
    let fields = settings
        .entry(group)
        .or_insert_with(|| Value::Object(Settings::new()));
    if let Value::Object(fields) = fields {
        fields.insert(key.into(), value);
    }
}

fn fields(
    settings: &mut Settings,
    group: &str,
    pairs: impl IntoIterator<Item = impl AsRef<str>>,
    separator: char,
    allowed: &[Field],
) {
    for pair in pairs {
        let Some((key, raw)) = pair.as_ref().split_once(separator) else {
            continue;
        };
        store_field(settings, group, key, raw, allowed);
    }
}

fn store_field(settings: &mut Settings, group: &str, key: &str, raw: &str, allowed: &[Field]) {
    let key = key.trim().trim_matches('"');
    if let Some((_, name, kind)) = allowed
        .iter()
        .find(|(field, _, _)| field.eq_ignore_ascii_case(key))
        && let Some(value) = kind.parse(raw)
    {
        store(settings, group, name, value);
    }
}

fn config_lines(text: &str) -> impl Iterator<Item = &str> {
    text.trim_start_matches('\u{feff}').lines().map(str::trim)
}

fn ini_lines<'a>(text: &'a str, sections: &'a [&str]) -> impl Iterator<Item = &'a str> {
    let mut in_section = false;
    config_lines(text).filter(move |line| {
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            in_section = sections
                .iter()
                .any(|name| name.eq_ignore_ascii_case(section.trim()));
            return false;
        }
        in_section && !line.starts_with([';', '#'])
    })
}

fn ini(text: &str, sections: &[&str], settings: &mut Settings, group: &str, allowed: &[Field]) {
    fields(settings, group, ini_lines(text, sections), '=', allowed);
}

const ENGINE: &str = "/Script/Engine.GameUserSettings";
const PUBG: &str = "/Script/TslGame.TslGameUserSettings";
const UE_VIDEO: &[Field] = &[
    ("ResolutionSizeX", "width", Integer),
    ("ResolutionSizeY", "height", Integer),
    ("FullscreenMode", "window_mode", Integer),
    ("FrameRateLimit", "frame_rate_limit", Float),
    ("bUseVSync", "vsync", Boolean),
    ("bUseDynamicResolution", "dynamic_resolution", Boolean),
    ("bUseHDRDisplayOutput", "hdr", Boolean),
];
const UE_QUALITY: &[Field] = &[
    ("sg.ResolutionQuality", "render_scale_percent", Float),
    ("sg.ViewDistanceQuality", "view_distance_quality", Integer),
    ("sg.AntiAliasingQuality", "antialiasing_quality", Integer),
    ("sg.ShadowQuality", "shadow_quality", Integer),
    ("sg.PostProcessQuality", "post_process_quality", Integer),
    ("sg.TextureQuality", "texture_quality", Integer),
    ("sg.EffectsQuality", "effects_quality", Integer),
    ("sg.FoliageQuality", "foliage_quality", Integer),
    ("sg.ShadingQuality", "shading_quality", Integer),
    ("sg.RayTracingQuality", "ray_tracing_quality", Integer),
];

fn unreal(text: &str, settings: &mut Settings, sections: &[&str]) {
    ini(text, sections, settings, "video", UE_VIDEO);
    ini(text, &["ScalabilityGroups"], settings, "video", UE_QUALITY);
}

fn parse_wuthering_waves(text: &str, settings: &mut Settings) {
    unreal(text, settings, &[ENGINE]);
    ini(
        text,
        &[ENGINE],
        settings,
        "video",
        &[
            ("FramePace", "frame_pace", Integer),
            ("GameQualitySettingLevel", "quality_preset", Integer),
        ],
    );
}

fn parse_fortnite(text: &str, settings: &mut Settings) {
    unreal(
        text,
        settings,
        &[ENGINE, "/Script/FortniteGame.FortGameUserSettings"],
    );
}

fn parse_valorant(text: &str, settings: &mut Settings) {
    let sections = &[ENGINE, "/Script/ShooterGame.ShooterGameUserSettings"];
    unreal(text, settings, sections);
    ini(
        text,
        sections,
        settings,
        "video",
        &[
            ("bLimitFPSAlways", "limit_fps_always", Boolean),
            ("MaxFPSAlways", "max_fps_always", Float),
            ("bLimitFPSInMenus", "limit_fps_in_menus", Boolean),
            ("MaxFPSInMenus", "max_fps_in_menus", Float),
        ],
    );
}

fn parse_pubg(text: &str, settings: &mut Settings) {
    unreal(text, settings, &[ENGINE, PUBG]);
    ini(
        text,
        &[ENGINE, PUBG],
        settings,
        "video",
        &[(
            "GraphicsAPI",
            "graphics_api",
            Choice(&["DX11", "DX11Enhanced", "DX12"]),
        )],
    );
    ini(
        text,
        &[PUBG],
        settings,
        "video",
        &[
            ("FpsCameraFov", "first_person_fov_degrees", Float),
            ("ScreenScale", "screen_scale_percent", Float),
            (
                "InGameFrameRateLimitType",
                "in_game_fps_limit_type",
                Choice(&["Unlimited", "DisplayBased", "Customizable"]),
            ),
            (
                "InGameCustomFrameRateLimit",
                "in_game_custom_fps_limit",
                Float,
            ),
            ("bMotionBlur", "motion_blur", Boolean),
            ("bSharpen", "sharpen", Boolean),
        ],
    );
    ini(
        text,
        &[PUBG],
        settings,
        "audio",
        &[
            ("MasterSoundVolume", "master_volume", Float),
            ("EffectSoundVolume", "effects_volume", Float),
            ("BGMSoundVolume", "music_volume", Float),
            (
                "bIsEnabledHrtfRemoteWeaponSound",
                "remote_weapon_hrtf",
                Boolean,
            ),
        ],
    );

    for line in ini_lines(text, &[PUBG]) {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("CustomInputSettins")
            || key.eq_ignore_ascii_case("CustomInputSettings")
        {
            let Some(body) = raw
                .trim()
                .strip_prefix('(')
                .and_then(|raw| raw.strip_suffix(')'))
            else {
                continue;
            };
            fields(
                settings,
                "input",
                tuple_fields(body),
                '=',
                &[
                    (
                        "MouseVerticalSensitivityMultiplierAdjusted",
                        "vertical_sensitivity_multiplier",
                        Float,
                    ),
                    ("bInvertMouse", "invert_mouse", Boolean),
                    (
                        "bIsUsingPerScopeMouseSensitivity",
                        "use_per_scope_mouse_sensitivity",
                        Boolean,
                    ),
                ],
            );
        }
    }
}

// Unreal exports nested input structs on a single line. Only examine scalar
// fields in the outer struct and leave keybinds, tuples and quoted data alone.
fn tuple_fields(text: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    text.split(move |ch| {
        if escaped {
            escaped = false;
            return false;
        }
        if quoted && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if !quoted {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' => return depth == 0,
                _ => {}
            }
        }
        false
    })
}

fn parse_league(text: &str, settings: &mut Settings) {
    ini(
        text,
        &["General"],
        settings,
        "input",
        &[("SystemMouseSpeed", "system_mouse_speed", Integer)],
    );
    ini(
        text,
        &["General"],
        settings,
        "video",
        &[
            ("Width", "width", Integer),
            ("Height", "height", Integer),
            ("WindowMode", "window_mode", Integer),
            ("WaitForVerticalSync", "vsync", Boolean),
        ],
    );
    ini(
        text,
        &["Performance"],
        settings,
        "video",
        &[
            ("FrameCapType", "frame_cap_mode", Integer),
            ("CharacterQuality", "character_quality", Integer),
            ("EnvironmentQuality", "environment_quality", Integer),
            ("EffectsQuality", "effects_quality", Integer),
            ("ShadowQuality", "shadow_quality", Integer),
            ("EnableFXAA", "fxaa", Boolean),
        ],
    );
}

fn parse_exile(text: &str, settings: &mut Settings) {
    ini(
        text,
        &["DISPLAY"],
        settings,
        "video",
        &[
            ("resolution_width", "width", Integer),
            ("resolution_height", "height", Integer),
            (
                "renderer_type",
                "graphics_api",
                Choice(&["DirectX11", "DirectX12", "Vulkan"]),
            ),
            ("fullscreen", "fullscreen", Boolean),
            ("borderless_windowed_fullscreen", "borderless", Boolean),
            (
                "vsync",
                "vsync_mode",
                Choice(&["Off", "On", "Locked", "Adaptive", "Fast"]),
            ),
            ("hdr", "hdr", Boolean),
            ("use_dynamic_resolution", "dynamic_resolution", Boolean),
            ("framerate_limit", "frame_rate_limit", Integer),
            (
                "framerate_limit_enabled",
                "frame_rate_limit_enabled",
                Boolean,
            ),
        ],
    );
    ini(
        text,
        &["SOUND"],
        settings,
        "audio",
        &[
            ("master_volume2", "master_volume", Float),
            ("sound_effects_volume2", "effects_volume", Float),
            ("music_volume2", "music_volume", Float),
            ("mute_in_background", "mute_in_background", Boolean),
        ],
    );
    ini(
        text,
        &["UI"],
        settings,
        "input",
        &[
            ("confine_mouse_to_window", "confine_mouse", Boolean),
            ("use_wasd_to_move", "use_wasd_to_move", Boolean),
        ],
    );
}

fn parse_roblox(text: &str, settings: &mut Settings) {
    for (group, tag, name, field, kind) in [
        (
            "input",
            "float",
            "MouseSensitivity",
            "mouse_sensitivity",
            Float,
        ),
        (
            "input",
            "float",
            "GamepadCameraSensitivity",
            "gamepad_camera_sensitivity",
            Float,
        ),
        ("video", "bool", "Fullscreen", "fullscreen", Boolean),
        (
            "video",
            "int",
            "GraphicsQualityLevel",
            "graphics_quality_level",
            Integer,
        ),
        (
            "video",
            "token",
            "SavedQualityLevel",
            "saved_quality_level",
            Integer,
        ),
    ] {
        let prefix = format!("<{tag} name=\"{name}\">");
        let suffix = format!("</{tag}>");
        if let Some(raw) = text
            .split_once(&prefix)
            .and_then(|(_, text)| text.split_once(&suffix).map(|(raw, _)| raw))
            && let Some(value) = kind.parse(raw)
        {
            store(settings, group, field, value);
        }
    }
}

fn parse_minecraft(text: &str, settings: &mut Settings) {
    fields(
        settings,
        "input",
        config_lines(text),
        ':',
        &[
            ("mouseSensitivity", "mouse_sensitivity", Float),
            ("mouseWheelSensitivity", "mouse_wheel_sensitivity", Float),
            ("invertXMouse", "invert_x", Boolean),
            ("invertYMouse", "invert_y", Boolean),
            ("invertMouse", "invert_y", Boolean),
            ("rawMouseInput", "raw_mouse_input", Boolean),
        ],
    );
    fields(
        settings,
        "video",
        config_lines(text),
        ':',
        &[
            ("fov", "fov_slider_value", Float),
            ("renderDistance", "render_distance_chunks", Integer),
            ("simulationDistance", "simulation_distance_chunks", Integer),
            ("maxFps", "frame_rate_limit", Integer),
            ("fullscreen", "fullscreen", Boolean),
            ("enableVsync", "vsync", Boolean),
            (
                "graphicsPreset",
                "graphics_preset",
                Choice(&["fast", "fancy", "fabulous", "custom"]),
            ),
        ],
    );
    fields(
        settings,
        "audio",
        config_lines(text),
        ':',
        &[
            ("soundCategory_master", "master_volume", Float),
            ("soundCategory_music", "music_volume", Float),
        ],
    );
}

fn quoted_pairs(text: &str) -> impl Iterator<Item = (&str, &str)> {
    config_lines(text).filter_map(|line| {
        let (key, value) = if let Some(line) = line.strip_prefix('"') {
            line.split_once('"')?
        } else {
            line.split_once(char::is_whitespace)?
        };
        Some((key, value.trim()))
    })
}

fn cfg_options(text: &str, settings: &mut Settings, group: &str, allowed: &[Field]) {
    for (key, raw) in quoted_pairs(text) {
        store_field(settings, group, key, raw, allowed);
    }
}

fn parse_rust(text: &str, settings: &mut Settings) {
    cfg_options(
        text,
        settings,
        "input",
        &[
            ("input.sensitivity", "mouse_sensitivity", Float),
            ("input.ads_sensitivity", "ads_sensitivity_multiplier", Float),
        ],
    );
    cfg_options(
        text,
        settings,
        "video",
        &[
            ("graphics.fov", "fov_degrees", Float),
            ("graphics.shadowquality", "shadow_quality", Integer),
            ("graphics.vsync", "vsync_mode", Integer),
            ("fps.limit", "frame_rate_limit", Integer),
        ],
    );
    cfg_options(
        text,
        settings,
        "audio",
        &[
            ("audio.master", "master_volume", Float),
            ("audio.game", "effects_volume", Float),
            ("audio.musicvolume", "music_volume", Float),
        ],
    );
}

fn parse_l4d2_input(text: &str, settings: &mut Settings) {
    cfg_options(
        text,
        settings,
        "input",
        &[
            ("sensitivity", "mouse_sensitivity", Float),
            ("m_rawinput", "raw_mouse_input", Boolean),
            ("m_filter", "mouse_filter", Boolean),
            ("m_pitch", "mouse_pitch_scale", Float),
            ("m_yaw", "mouse_yaw_scale", Float),
            (
                "zoom_sensitivity_ratio",
                "zoom_sensitivity_multiplier",
                Float,
            ),
        ],
    );
    cfg_options(
        text,
        settings,
        "video",
        &[("fps_max", "frame_rate_limit", Float)],
    );
    cfg_options(
        text,
        settings,
        "audio",
        &[
            ("volume", "master_volume", Float),
            ("snd_musicvolume", "music_volume", Float),
        ],
    );
}

fn parse_l4d2_video(text: &str, settings: &mut Settings) {
    cfg_options(
        text,
        settings,
        "video",
        &[
            ("setting.defaultres", "width", Integer),
            ("setting.defaultresheight", "height", Integer),
            ("setting.fullscreen", "fullscreen", Boolean),
            ("setting.nowindowborder", "borderless", Boolean),
            ("setting.mat_vsync", "vsync", Boolean),
            ("setting.mat_antialias", "antialiasing_level", Integer),
        ],
    );
}

fn parse_apex_input(text: &str, settings: &mut Settings) {
    let first_scope = "mouse_zoomed_sensitivity_scalar_";
    for (key, raw) in quoted_pairs(text) {
        store_field(
            settings,
            "input",
            key,
            raw,
            &[
                ("mouse_sensitivity", "mouse_sensitivity", Float),
                (
                    "mouse_zoomed_sensitivity_scalar_0",
                    "ads_sensitivity_multiplier",
                    Float,
                ),
                (
                    "mouse_use_per_scope_sensitivity_scalars",
                    "use_per_scope_sensitivity",
                    Boolean,
                ),
                ("m_rawinput", "raw_mouse_input", Boolean),
            ],
        );
        if let Some(scope) = key.strip_prefix(first_scope)
            && let Ok(scope) = scope.parse::<u8>()
            && (1..=7).contains(&scope)
            && let Some(value) = Float.parse(raw)
        {
            store(
                settings,
                "input",
                &format!("scope_{scope}_sensitivity_multiplier"),
                value,
            );
        }
    }
}

fn parse_monster_hunter_rise(text: &str, settings: &mut Settings) {
    ini(
        text,
        &["Application"],
        settings,
        "video",
        &[
            ("WindowModeOption", "window_mode_option", Integer),
            ("ResolutionOption", "resolution_option", Integer),
            ("AspectRatioOption", "aspect_ratio_option", Integer),
        ],
    );
}

fn parse_monster_hunter_wilds(text: &str, settings: &mut Settings) {
    ini(
        text,
        &["Graphics"],
        settings,
        "video",
        &[
            ("MaxFPS", "frame_rate_limit", Integer),
            (
                "FullScreenDisplayModeIndex",
                "fullscreen_display_mode_index",
                Integer,
            ),
            (
                "WindowMode",
                "window_mode",
                Choice(&["Window", "Windowed", "Borderless", "Fullscreen"]),
            ),
            ("VSync", "vsync", Boolean),
            ("HDRMode", "hdr", Boolean),
            ("ImageQualityRate", "image_quality_rate", Float),
        ],
    );
    for line in ini_lines(text, &["Graphics"]) {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("NormalWindowResolution")
            && let Some((width, height)) = raw
                .trim()
                .strip_prefix('(')
                .and_then(|raw| raw.strip_suffix(')'))
                .and_then(|raw| raw.split_once(','))
            && let (Some(width), Some(height)) = (Integer.parse(width), Integer.parse(height))
        {
            store(settings, "video", "windowed_width", width);
            store(settings, "video", "windowed_height", height);
        }
    }
}

fn parse_apex_video(text: &str, settings: &mut Settings) {
    for (key, raw) in quoted_pairs(text) {
        store_field(
            settings,
            "video",
            key,
            raw,
            &[
                ("setting.defaultres", "width", Integer),
                ("setting.defaultresheight", "height", Integer),
                ("setting.fullscreen", "fullscreen", Boolean),
                ("setting.nowindowborder", "borderless", Boolean),
                ("setting.mat_vsync_mode", "vsync_mode", Integer),
                ("setting.mat_antialias_mode", "antialiasing_mode", Integer),
                ("setting.stream_memory", "texture_streaming_budget", Integer),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_pubg_selected_settings_without_keybinds_or_unrelated_lines() {
        let mut settings = Settings::new();
        parse_pubg(
            "\u{feff}[/Script/TslGame.TslGameUserSettings]\nFpsCameraFov=90.0\n\
             CustomInputSettins=(ActionKeyList=((Name=\"A,B\",bInvertMouse=True)),\
             bInvertMouse=False,MouseVerticalSensitivityMultiplierAdjusted=1.2)\n\
             MasterSoundVolume=50\n[/Script/Engine.GameUserSettings]\nResolutionSizeX=1920\n\
             [Private]\nFpsCameraFov=999\nToken=never include this\n",
            &mut settings,
        );
        assert_eq!(
            Value::Object(settings),
            json!({
                "video": {"first_person_fov_degrees": 90.0, "width": 1920},
                "input": {"invert_mouse": false, "vertical_sensitivity_multiplier": 1.2},
                "audio": {"master_volume": 50.0},
            })
        );
    }

    #[test]
    fn selects_executables_without_capturing_java_or_unreal_unrelated_processes() {
        let no_docs = || panic!("this executable does not need Documents");
        let cases = [
            ("League of Legends.exe", "league_of_legends"),
            ("TslGame.exe", "pubg"),
            ("VALORANT-Win64-Shipping.exe", "valorant"),
            ("FortniteClient-Win64-Shipping.exe", "fortnite"),
            ("RobloxPlayerBeta.exe", "roblox"),
            ("Minecraft Launcher/runtime/bin/javaw.exe", "minecraft_java"),
            (
                "Wuthering Waves Game/Client/Binaries/Win64/Client-Win64-Shipping.exe",
                "wuthering_waves",
            ),
            ("r5apex_dx12.exe", "apex_legends"),
            ("RustClient.exe", "rust"),
            ("left4dead2.exe", "left_4_dead_2"),
            ("MonsterHunterRise.exe", "monster_hunter_rise"),
            ("MonsterHunterWilds.exe", "monster_hunter_wilds"),
        ];
        for (exe, id) in cases {
            assert_eq!(for_executable(Path::new(exe), no_docs).unwrap().id(), id);
        }
        for exe in ["javaw.exe", "Client-Win64-Shipping.exe", "LeagueClient.exe"] {
            assert!(for_executable(Path::new(exe), no_docs).is_none());
        }
        let game = for_executable(Path::new("Path of Exile2/PathOfExile.exe"), || None).unwrap();
        assert_eq!(game.id(), "path_of_exile_2");
        assert_eq!(game.read_settings(), None);
    }

    #[test]
    fn parses_minecraft_and_roblox_with_valid_values_only() {
        let mut settings = Settings::new();
        parse_minecraft(
            "mouseSensitivity:0.5\nfov:0.0\nrawMouseInput:true\nmaxFps:??\n",
            &mut settings,
        );
        assert_eq!(
            Value::Object(settings),
            json!({
                "input": {"mouse_sensitivity": 0.5, "raw_mouse_input": true},
                "video": {"fov_slider_value": 0.0},
            })
        );

        let mut settings = Settings::new();
        parse_roblox(
            r#"<float name="MouseSensitivity">1.5</float>
            <bool name="Fullscreen">false</bool><string name="Username">exclude</string>"#,
            &mut settings,
        );
        assert_eq!(
            Value::Object(settings),
            json!({
                "input": {"mouse_sensitivity": 1.5}, "video": {"fullscreen": false},
            })
        );
    }

    #[test]
    fn parses_installed_source_and_rust_cfg_options() {
        let mut settings = Settings::new();
        parse_rust(
            "input.sensitivity \"1\"\ninput.ads_sensitivity \"0.75\"\ngraphics.fov \"75\"\n",
            &mut settings,
        );
        assert_eq!(
            Value::Object(settings),
            json!({
                "input": {"mouse_sensitivity": 1.0, "ads_sensitivity_multiplier": 0.75},
                "video": {"fov_degrees": 75.0},
            })
        );

        let mut settings = Settings::new();
        parse_l4d2_input("sensitivity \"3\"\nm_rawinput \"1\"\n", &mut settings);
        parse_l4d2_video("\"setting.defaultres\" \"1920\"\n", &mut settings);
        assert_eq!(
            Value::Object(settings),
            json!({
                "input": {"mouse_sensitivity": 3.0, "raw_mouse_input": true},
                "video": {"width": 1920},
            })
        );
    }

    #[test]
    fn apex_options_exclude_unrelated_console_commands_and_bindings() {
        let mut settings = Settings::new();
        parse_apex_input(
            "bind_US_standard \"w\" \"forward\"\nmouse_sensitivity \"1.75\"\n\
             mouse_zoomed_sensitivity_scalar_0 \"0.8\"\nmouse_zoomed_sensitivity_scalar_2 \"1\"\n",
            &mut settings,
        );
        parse_apex_video(
            r#""setting.defaultres" "1920"
            "setting.defaultresheight" "1080"
            "setting.fullscreen" "1""#,
            &mut settings,
        );
        assert_eq!(
            Value::Object(settings),
            json!({
                "input": {"mouse_sensitivity": 1.75, "ads_sensitivity_multiplier": 0.8, "scope_2_sensitivity_multiplier": 1.0},
                "video": {"width": 1920, "height": 1080, "fullscreen": true},
            })
        );
    }
}
