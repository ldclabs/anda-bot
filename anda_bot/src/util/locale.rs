//! UI locale detection for native dialogs and notices.
//!
//! Resolves the language Anda Desktop was set to, then the platform preference
//! list, then `LC_ALL`/`LC_MESSAGES`/`LANG`, across the six locales native
//! strings are translated into.

use std::path::Path;

/// The locale for native dialogs and notices: the language Anda Desktop was
/// set to, else the system language, else English.
pub fn ui_locale(home: &Path) -> &'static str {
    persisted_ui_language(home)
        .and_then(|language| supported_locale(&normalize_tag(&language)))
        .or_else(|| first_match(system_locale_tags(), supported_locale))
        .unwrap_or("en")
}

/// Normalized locale tags in decreasing order of user preference: the
/// persisted Anda Desktop UI language first (when present), followed by OS
/// display/locale preferences and POSIX locale environment variables.
pub fn preferred_locale_tags(home: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ui) = persisted_ui_language(home) {
        let norm = normalize_tag(&ui);
        if !norm.is_empty() {
            out.push(norm);
        }
    }
    for raw in system_locale_tags() {
        let norm = normalize_tag(&raw);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

/// The UI language Anda Desktop persists at `launcher/ui.json` (the path the
/// retired tray launcher used, kept so existing settings still apply). Read
/// per call: the desktop may rewrite the file while the daemon runs.
pub fn persisted_ui_language(home: &Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct UiSettings {
        #[serde(default)]
        language: String,
    }

    let content = std::fs::read_to_string(home.join("launcher").join("ui.json")).ok()?;
    let settings = serde_json::from_str::<UiSettings>(&content).ok()?;
    let language = settings.language.trim();
    (!language.is_empty()).then(|| language.to_string())
}

/// Maps a tag normalized by [`normalize_tag`] to one of the six locales
/// native strings are translated into.
fn supported_locale(tag: &str) -> Option<&'static str> {
    if tag.starts_with("chinese") {
        return Some("zh-Hans");
    }
    ["zh", "ru", "ar", "fr", "es", "en"]
        .into_iter()
        .find(|prefix| {
            tag.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
        .map(|prefix| if prefix == "zh" { "zh-Hans" } else { prefix })
}

/// Locale tags in decreasing order of user preference.
///
/// The platform's own preference list comes first, then the POSIX environment
/// variables. Tags are raw: pass each through [`normalize_tag`] before
/// matching, or use [`first_match`], which does it for you. The list is empty
/// when the platform exposes no preference and the environment is unset, so
/// every caller needs a fallback language.
fn system_locale_tags() -> Vec<String> {
    let mut tags = platform_locale_tags();
    tags.extend(environment_locale_tags());
    tags
}

/// Returns the first language `map` recognizes, trying `tags` in order.
///
/// Each tag is normalized before it reaches `map`, so `map` only ever sees a
/// lowercase, dash-separated tag with any encoding suffix and surrounding
/// quotes removed: `"zh_CN.UTF-8"` arrives as `zh-cn`. Returns `None` when no
/// tag is recognized; callers supply their own default language.
fn first_match<T, I>(tags: I, map: impl Fn(&str) -> Option<T>) -> Option<T>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    tags.into_iter()
        .find_map(|tag| map(&normalize_tag(tag.as_ref())))
}

/// Normalizes a raw locale tag for prefix matching.
///
/// Trims whitespace and quotes (macOS `defaults read` emits quoted values),
/// drops any `.UTF-8`-style encoding suffix, converts POSIX underscores to
/// dashes, and lowercases: `"zh_CN.UTF-8"` becomes `zh-cn`.
fn normalize_tag(tag: &str) -> String {
    tag.trim()
        .trim_matches('"')
        .split('.')
        .next()
        .unwrap_or_default()
        .replace('_', "-")
        .to_ascii_lowercase()
}

#[cfg(target_os = "macos")]
fn platform_locale_tags() -> Vec<String> {
    let mut tags = macos_defaults_languages();
    if let Some(locale) = macos_defaults_value("AppleLocale") {
        tags.push(locale);
    }
    tags
}

#[cfg(target_os = "macos")]
fn macos_defaults_languages() -> Vec<String> {
    let Some(output) = macos_defaults_value("AppleLanguages") else {
        return Vec::new();
    };

    output
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .trim_end_matches(',')
                .trim()
                .trim_matches('"')
                .to_string()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

#[cfg(target_os = "macos")]
fn macos_defaults_value(key: &str) -> Option<String> {
    let output = std::process::Command::new("defaults")
        .arg("read")
        .arg("-g")
        .arg(key)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The Windows display languages, then the regional format locale, mirroring
/// `AppleLanguages` then `AppleLocale` on macOS. The regional format alone is
/// not the UI language: an English Windows set to the China region would
/// otherwise get Chinese dialogs.
#[cfg(windows)]
fn platform_locale_tags() -> Vec<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;

    let mut tags = windows_ui_languages();
    // LOCALE_NAME_MAX_LENGTH; the returned length counts the trailing NUL.
    let mut locale = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(locale.as_mut_ptr(), locale.len() as i32) };
    if len > 1 {
        tags.push(String::from_utf16_lossy(&locale[..len as usize - 1]));
    }
    tags
}

/// The display languages in preference order (Settings > Time & language).
#[cfg(windows)]
fn windows_ui_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

    // The first call only reports the length of a double-NUL-terminated list
    // such as `zh-CN\0en-US\0\0`.
    let mut count = 0;
    let mut len = 0;
    let status = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if status == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; len as usize];
    let status = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut len)
    };
    if status == 0 {
        return Vec::new();
    }
    buffer
        .split(|&ch| ch == 0)
        .filter(|tag| !tag.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_locale_tags() -> Vec<String> {
    Vec::new()
}

fn environment_locale_tags() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|value| !value.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn language(tag: &str) -> Option<&'static str> {
        if tag.starts_with("zh") {
            Some("zh")
        } else if tag.starts_with("en") {
            Some("en")
        } else {
            None
        }
    }

    #[test]
    fn normalize_tag_strips_quotes_encoding_and_case() {
        assert_eq!(normalize_tag("  \"zh_CN.UTF-8\" "), "zh-cn");
        assert_eq!(normalize_tag("en-US"), "en-us");
        assert_eq!(normalize_tag(""), "");
    }

    #[test]
    fn first_match_returns_the_earliest_recognized_tag() {
        assert_eq!(
            first_match(["fr-FR", "zh-Hans", "en-US"], language),
            Some("zh")
        );
        assert_eq!(first_match(["zh_CN.UTF-8"], language), Some("zh"));
        assert_eq!(first_match(["fr-FR", "de-DE"], language), None);
        assert_eq!(first_match(Vec::<String>::new(), language), None);
    }

    #[test]
    fn system_locale_tags_is_readable_without_panicking() {
        let _ = system_locale_tags();
    }

    #[test]
    fn supported_locale_maps_normalized_tags() {
        assert_eq!(supported_locale("zh-cn"), Some("zh-Hans"));
        assert_eq!(supported_locale("zh-hans"), Some("zh-Hans"));
        assert_eq!(supported_locale("chinese (simplified)"), Some("zh-Hans"));
        assert_eq!(supported_locale("fr-fr"), Some("fr"));
        assert_eq!(supported_locale("en"), Some("en"));
        assert_eq!(supported_locale("de-de"), None);
        assert_eq!(supported_locale("eng"), None);
    }

    #[test]
    fn ui_locale_prefers_the_persisted_desktop_language() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(persisted_ui_language(home.path()), None);

        let ui_path = home.path().join("launcher").join("ui.json");
        std::fs::create_dir_all(ui_path.parent().unwrap()).unwrap();
        std::fs::write(&ui_path, r#"{"language": "zh-Hans"}"#).unwrap();
        assert_eq!(
            persisted_ui_language(home.path()).as_deref(),
            Some("zh-Hans")
        );
        assert_eq!(ui_locale(home.path()), "zh-Hans");
        std::fs::write(&ui_path, r#"{"language": "es"}"#).unwrap();
        assert_eq!(ui_locale(home.path()), "es");

        std::fs::write(&ui_path, r#"{"language": "  "}"#).unwrap();
        assert_eq!(persisted_ui_language(home.path()), None);
        std::fs::write(&ui_path, "not json").unwrap();
        assert_eq!(persisted_ui_language(home.path()), None);
    }
}
