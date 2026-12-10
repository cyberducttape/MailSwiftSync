//! Whether the person hid the guided first-migration steps on Overview.
//! Kept apart from the appearance file so saving appearance never resets it.

use std::io::Read;
use std::path::PathBuf;

const MAX_FILE_BYTES: u64 = 4096;

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct GuidePreference {
    #[serde(default)]
    first_migration_guide_hidden: bool,
}

fn path() -> PathBuf {
    dirs_next::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("mailswiftsync/guide.toml")
}

pub(crate) fn load_guide_hidden() -> bool {
    // Tests must neither depend on nor overwrite the developer's own choice.
    if cfg!(test) {
        return false;
    }
    let text = (|| {
        let file = std::fs::File::open(path()).ok()?;
        let mut text = String::new();
        file.take(MAX_FILE_BYTES).read_to_string(&mut text).ok()?;
        Some(text)
    })();
    text.and_then(|text| toml::from_str::<GuidePreference>(&text).ok())
        .unwrap_or_default()
        .first_migration_guide_hidden
}

pub(crate) fn save_guide_hidden(hidden: bool) -> Result<(), String> {
    if cfg!(test) {
        return Ok(());
    }
    let path = path();
    if let Some(parent) = path.parent() {
        crate::credentials::ensure_private_directory(parent).map_err(|error| error.to_string())?;
    }
    let content = toml::to_string_pretty(&GuidePreference {
        first_migration_guide_hidden: hidden,
    })
    .map_err(|error| error.to_string())?;
    crate::atomic_artifact::write_private_atomic(&path, &content).map_err(|error| error.to_string())
}
