//! Interface language. Both versions of a phrase are written together: `t!("Hello", "Привет")`,
//! so a translation cannot be forgotten: the program simply will not compile.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

/// The window with buttons passes the language to the programs it starts in this variable.
pub const LANG_ENV: &str = "FRAMEBEAM_LANG";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lang {
    En,
    Ru,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
        }
    }

    /// Understands both the short code and the full one, such as `ru-RU` or `ru_RU.UTF-8`.
    fn parse(text: &str) -> Option<Self> {
        match text.trim().split(['-', '_', '.']).next()?.to_lowercase().as_str() {
            "en" => Some(Lang::En),
            "ru" => Some(Lang::Ru),
            _ => None,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Lang::En as u8);

pub fn current() -> Lang {
    if CURRENT.load(Relaxed) == Lang::Ru as u8 { Lang::Ru } else { Lang::En }
}

pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Relaxed);
}

/// Chooses the language at startup: the `--lang` option, then the environment variable,
/// then the last choice in the window, then the system language. Falls back to English.
pub fn init() {
    let lang = from_arguments(std::env::args())
        .or_else(|| Lang::parse(&std::env::var(LANG_ENV).ok()?))
        .or_else(|| Lang::parse(&std::fs::read_to_string(settings_file()?).ok()?))
        .or_else(|| Lang::parse(&sys_locale::get_locale()?));
    set(lang.unwrap_or(Lang::En));
}

/// `--help` is translated too, so the language is needed before clap parses the arguments.
fn from_arguments(mut args: impl Iterator<Item = String>) -> Option<Lang> {
    while let Some(arg) = args.next() {
        if arg == "--lang" {
            return Lang::parse(&args.next()?);
        }
        if let Some(value) = arg.strip_prefix("--lang=") {
            return Lang::parse(value);
        }
    }
    None
}

/// Remembers the choice for the next launches. It is fine if this fails.
pub fn save(lang: Lang) {
    if let Some(path) = settings_file() {
        if let Some(folder) = path.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let _ = std::fs::write(path, lang.code());
    }
}

fn settings_file() -> Option<PathBuf> {
    let folder = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if let Some(folder) = std::env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(folder)
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".config")
    };
    Some(folder.join("framebeam").join("language"))
}

/// For constant phrases without substitutions.
pub fn tr(en: &'static str, ru: &'static str) -> &'static str {
    match current() {
        Lang::En => en,
        Lang::Ru => ru,
    }
}

/// The same with substitutions, like `format!`: `t!("{n} files", "файлов: {n}")`.
macro_rules! t {
    ($en:literal, $ru:literal $(, $($args:tt)*)?) => {
        match $crate::lang::current() {
            $crate::lang::Lang::En => format!($en $(, $($args)*)?),
            $crate::lang::Lang::Ru => format!($ru $(, $($args)*)?),
        }
    };
}
pub(crate) use t;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_system_locales() {
        assert_eq!(Lang::parse("ru-RU"), Some(Lang::Ru));
        assert_eq!(Lang::parse("ru_RU.UTF-8\n"), Some(Lang::Ru));
        assert_eq!(Lang::parse("EN"), Some(Lang::En));
        assert_eq!(Lang::parse("de-DE"), None);
        assert_eq!(Lang::parse(""), None);
    }

    #[test]
    fn reads_language_from_arguments() {
        let find = |text: &str| from_arguments(text.split(' ').map(str::to_owned));
        assert_eq!(find("app view --lang ru"), Some(Lang::Ru));
        assert_eq!(find("app --lang=en stream"), Some(Lang::En));
        assert_eq!(find("app stream --fps 60"), None);
        assert_eq!(find("app --lang"), None);
    }
}
