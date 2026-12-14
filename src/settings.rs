//! Choices that survive a restart. Each one is a small text file in the user's settings folder.

use std::path::PathBuf;

pub fn path(name: &str) -> Option<PathBuf> {
    Some(folder()?.join(name))
}

pub fn read(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(path(name)?).ok()?;
    Some(text.trim().to_owned())
}

/// It is fine if this fails: the choice will simply be forgotten.
pub fn write(name: &str, value: &str) {
    if let Some(folder) = folder() {
        let _ = std::fs::create_dir_all(&folder);
        let _ = std::fs::write(folder.join(name), value);
    }
}

fn folder() -> Option<PathBuf> {
    let folder = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if let Some(folder) = std::env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(folder)
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".config")
    };
    Some(folder.join("framebeam"))
}
