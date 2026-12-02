mod blizzard;
mod other;
mod overwatch;
mod regional;

use std::path::{Path, PathBuf};

use serde_json::Value;

use overwatch::OverwatchAdapter;

pub(crate) trait GameAdapter {
    fn id(&self) -> &str;

    fn read_settings(&self) -> Option<Value> {
        None
    }

    fn poll(&mut self, _now_qpc: u64) -> Option<Value> {
        None
    }

    fn summarize(&self) -> Option<Value> {
        None
    }
}

struct GenericAdapter;

impl GameAdapter for GenericAdapter {
    fn id(&self) -> &str {
        "generic"
    }
}

#[cfg(windows)]
pub(crate) fn for_executable(executable: &Path) -> Box<dyn GameAdapter> {
    select(executable, documents_folder)
}

fn select(executable: &Path, documents: impl Fn() -> Option<PathBuf>) -> Box<dyn GameAdapter> {
    if OverwatchAdapter::matches(executable) {
        return Box::new(OverwatchAdapter::new(documents()));
    }
    blizzard::for_executable(executable, &documents)
        .or_else(|| other::for_executable(executable, &documents))
        .or_else(|| regional::for_executable(executable))
        .unwrap_or_else(|| Box::new(GenericAdapter))
}

#[cfg(windows)]
fn documents_folder() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None).ok()?;
        let documents = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Some(documents)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;

    use super::select;

    #[test]
    fn selects_overwatch_from_the_executable_name() {
        let mut adapter = select(&Path::new("retail").join("OVERWATCH.EXE"), || None);
        assert_eq!(adapter.id(), "overwatch");
        assert_eq!(adapter.read_settings(), None);
        assert_eq!(adapter.poll(0), None);
        assert_eq!(adapter.summarize(), None);
    }

    #[test]
    fn reads_overwatch_settings_from_the_documents_folder() {
        let documents = std::env::temp_dir().join(format!(
            "walnut-overwatch-adapter-test-{}",
            std::process::id()
        ));
        fs::create_dir(&documents).unwrap();
        let settings_dir = documents.join("Overwatch/Settings");
        let adapter = select(Path::new("Overwatch.exe"), || Some(documents.clone()));
        let before = adapter.read_settings();
        fs::create_dir_all(&settings_dir).unwrap();
        let file = settings_dir.join("Settings_v0.ini");
        let config = "[Render.13]\nHorizontalFOV = \"103.000000\"\n";
        fs::write(&file, config).unwrap();
        let after = adapter.read_settings();
        let saved = fs::read_to_string(&file).unwrap();
        fs::remove_dir_all(&documents).unwrap();

        assert_eq!(before, None);
        assert_eq!(
            after,
            Some(json!({"source": "game_config", "video": {"horizontal_fov_degrees": 103.0}}))
        );
        assert_eq!(saved, config);
    }

    #[test]
    fn uses_generic_adapter_for_other_executables() {
        let adapter = select(Path::new("Overwatch Launcher.exe"), || {
            panic!("the generic adapter does not need the Documents folder")
        });
        assert_eq!(adapter.id(), "generic");
        assert_eq!(adapter.read_settings(), None);
    }
}
