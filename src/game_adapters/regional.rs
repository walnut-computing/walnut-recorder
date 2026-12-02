use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::GameAdapter;

const ENGINE_SECTION: &str = "/Script/Engine.GameUserSettings";
const M1_SECTION: &str = "/Script/M1.M1GameUserSettings";
const TL_SECTION: &str = "/Script/TLClient.TLGameUserSettings";
const MAX_CONFIG_BYTES: u64 = 1 << 20;

#[derive(Clone, Copy)]
enum Game {
    FirstDescendant,
    ThroneAndLiberty,
}

struct UnrealSettings {
    game: Game,
    path: Option<PathBuf>,
}

pub(super) fn for_executable(executable: &Path) -> Option<Box<dyn GameAdapter>> {
    let name = executable.file_name()?.to_str()?.to_ascii_lowercase();
    let game = match name.as_str() {
        "thefirstdescendant.exe" | "m1-win64-shipping.exe" => Game::FirstDescendant,
        "tl.exe" | "tl-win64-shipping.exe" => Game::ThroneAndLiberty,
        _ => return None,
    };
    let relative_path = match game {
        Game::FirstDescendant => "M1/Saved/Config/Windows/GameUserSettings.ini",
        Game::ThroneAndLiberty => "TL/Saved/Config/WindowsNoEditor/GameUserSettings.ini",
    };
    let path = std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join(relative_path));
    Some(Box::new(UnrealSettings { game, path }))
}

impl GameAdapter for UnrealSettings {
    fn id(&self) -> &str {
        match self.game {
            Game::FirstDescendant => "the_first_descendant",
            Game::ThroneAndLiberty => "throne_and_liberty",
        }
    }

    fn read_settings(&self) -> Option<Value> {
        let mut contents = String::new();
        let file = File::open(self.path.as_ref()?).ok()?;
        let len = file
            .take(MAX_CONFIG_BYTES + 1)
            .read_to_string(&mut contents)
            .ok()?;
        if len as u64 > MAX_CONFIG_BYTES {
            return None;
        }
        parse(self.game, &contents)
    }
}

fn parse(game: Game, contents: &str) -> Option<Value> {
    let mut video = Map::new();
    let mut input = Map::new();
    let mut graphics = Map::new();
    let mut section = "";
    let game_section = match game {
        Game::FirstDescendant => M1_SECTION,
        Game::ThroneAndLiberty => TL_SECTION,
    };
    for line in contents
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
    {
        if let Some(header) = line
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
        {
            section = header.trim();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if section.eq_ignore_ascii_case("ScalabilityGroups") {
            if let Some((_, name)) = GRAPHICS_FIELDS
                .iter()
                .find(|(field, _)| key.eq_ignore_ascii_case(field))
                && let Some(level) = nonnegative(value)
            {
                graphics.insert((*name).into(), level);
            }
            continue;
        }
        if section.eq_ignore_ascii_case(M1_SECTION)
            && matches!(game, Game::FirstDescendant)
            && let Some((_, name)) = M1_INPUT_FIELDS
                .iter()
                .find(|(field, _)| key.eq_ignore_ascii_case(field))
            && let Some(value) = parse_field(key, value)
        {
            input.insert((*name).into(), value);
            continue;
        }
        if !(section.eq_ignore_ascii_case(ENGINE_SECTION)
            || section.eq_ignore_ascii_case(game_section))
        {
            continue;
        }
        if let Some((_, name)) = VIDEO_FIELDS
            .iter()
            .find(|(field, _)| key.eq_ignore_ascii_case(field))
            && let Some(value) = parse_field(key, value)
        {
            video.insert((*name).into(), value);
        }
    }
    let groups = [("video", video), ("input", input), ("graphics", graphics)];
    let mut result = Map::new();
    for (name, group) in groups {
        if !group.is_empty() {
            result.insert(name.into(), Value::Object(group));
        }
    }
    if result.is_empty() {
        return None;
    }
    result.insert("source".into(), json!("game_config"));
    Some(Value::Object(result))
}

fn nonnegative(value: &str) -> Option<Value> {
    value.parse::<u32>().ok().map(Value::from).or_else(|| {
        let value: f64 = value.parse().ok()?;
        (value.is_finite() && value >= 0.0).then(|| Value::from(value))
    })
}

fn parse_field(key: &str, value: &str) -> Option<Value> {
    if !key.starts_with(['b', 'B']) {
        nonnegative(value)
    } else if value.eq_ignore_ascii_case("true") {
        Some(Value::Bool(true))
    } else if value.eq_ignore_ascii_case("false") {
        Some(Value::Bool(false))
    } else {
        None
    }
}

const VIDEO_FIELDS: &[(&str, &str)] = &[
    ("ResolutionSizeX", "width"),
    ("ResolutionSizeY", "height"),
    ("FullscreenMode", "window_mode"),
    ("FrameRateLimit", "frame_rate_limit"),
    ("bUseVSync", "vsync"),
    ("bUseDynamicResolution", "dynamic_resolution"),
];

const M1_INPUT_FIELDS: &[(&str, &str)] = &[
    (
        "bIndividualMouseSensitivity",
        "individual_mouse_sensitivity",
    ),
    ("MouseSensitivity_Normal", "mouse_sensitivity"),
    ("MouseSensitivity_Zoom", "zoom_sensitivity"),
    ("MouseSensitivity_Zoom_AR", "zoom_sensitivity_ar"),
    ("MouseSensitivity_Zoom_BR", "zoom_sensitivity_br"),
    ("MouseSensitivity_Zoom_HC", "zoom_sensitivity_hc"),
    ("MouseSensitivity_Zoom_HG", "zoom_sensitivity_hg"),
    ("MouseSensitivity_Zoom_LNC", "zoom_sensitivity_lnc"),
    ("MouseSensitivity_Zoom_MG", "zoom_sensitivity_mg"),
    ("MouseSensitivity_Zoom_SCR", "zoom_sensitivity_scr"),
    ("MouseSensitivity_Zoom_SG", "zoom_sensitivity_sg"),
    ("MouseSensitivity_Zoom_SMG", "zoom_sensitivity_smg"),
    ("MouseSensitivity_Zoom_SR", "zoom_sensitivity_sr"),
    ("MouseSensitivity_Zoom_TR", "zoom_sensitivity_tr"),
    ("GamepadSensitivity_NormalX", "gamepad_sensitivity_x"),
    ("GamepadSensitivity_NormalY", "gamepad_sensitivity_y"),
    ("GamepadSensitivity_ZoomX", "gamepad_zoom_sensitivity_x"),
    ("GamepadSensitivity_ZoomY", "gamepad_zoom_sensitivity_y"),
];

const GRAPHICS_FIELDS: &[(&str, &str)] = &[
    ("sg.ResolutionQuality", "resolution_scale"),
    ("sg.ViewDistanceQuality", "view_distance"),
    ("sg.AntiAliasingQuality", "anti_aliasing"),
    ("sg.ShadowQuality", "shadow"),
    ("sg.GlobalIlluminationQuality", "global_illumination"),
    ("sg.ReflectionQuality", "reflections"),
    ("sg.PostProcessQuality", "post_processing"),
    ("sg.TextureQuality", "texture"),
    ("sg.EffectsQuality", "effects"),
    ("sg.FoliageQuality", "foliage"),
    ("sg.ShadingQuality", "shading"),
    ("sg.MeshQuality", "mesh"),
    ("sg.PhysicsQuality", "physics"),
    ("sg.RayTracingQuality", "ray_tracing"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_allowlisted_fields_from_the_game_sections() {
        let config = concat!(
            "[/Script/M1.M1GameUserSettings]\n",
            "MouseSensitivity_Normal=34.000000\nMouseSensitivity_Zoom=32.5\n",
            "bIndividualMouseSensitivity=False\nSecret=12\n",
            "ResolutionSizeX=2560\nbUseVSync=True\nFrameRateLimit=nan\nResolutionSizeY=false\n",
            "[ScalabilityGroups]\nsg.ShadowQuality=2\nsg.Unrelated=44\n",
            "[Other]\nResolutionSizeX=10\n",
        );
        assert_eq!(
            parse(Game::FirstDescendant, config),
            Some(json!({
                "source": "game_config",
                "input": {
                    "mouse_sensitivity": 34.0,
                    "zoom_sensitivity": 32.5,
                    "individual_mouse_sensitivity": false,
                },
                "video": {"width": 2560, "vsync": true},
                "graphics": {"shadow": 2},
            }))
        );
        assert_eq!(
            parse(Game::ThroneAndLiberty, "[Other]\nFrameRateLimit=1"),
            None
        );
    }
}
