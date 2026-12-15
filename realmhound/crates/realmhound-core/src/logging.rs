//! Path redaction and account-ID masking helpers for safe logging.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Known host directory roots used to strip user-identifying path prefixes.
#[derive(Debug, Clone, Default)]
pub struct PathRoots {
    pub data_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub game_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

impl PathRoots {
    /// Resolve host roots once without performing filesystem traversal.
    pub fn detect() -> Self {
        let home_dir = dirs::home_dir();
        let data_dir = dirs::data_local_dir().map(|d| d.join("RealmHound"));

        #[cfg(target_os = "linux")]
        let state_dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home_dir.as_ref().map(|h| h.join(".local/state")))
            .map(|base| base.join("RealmHound"));
        #[cfg(not(target_os = "linux"))]
        let state_dir = None;

        let game_dir = std::env::var_os("REALMHOUND_GAME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                #[cfg(target_os = "macos")]
                {
                    home_dir
                        .as_ref()
                        .map(|h| h.join(".local/share/RealmOfTheMadGod/Production"))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    dirs::data_local_dir().map(|d| d.join("RealmOfTheMadGod/Production"))
                }
            });

        Self {
            data_dir,
            state_dir,
            game_dir,
            home_dir,
        }
    }
}

/// Redact a path against cached host roots (`<DATA_DIR>`, `<GAME_DIR>`, `<HOME>`).
pub fn redact_path(path: &Path) -> String {
    static ROOTS: OnceLock<PathRoots> = OnceLock::new();
    redact_path_with_roots(path, ROOTS.get_or_init(PathRoots::detect))
}

/// Pure, hermetic path redaction for tests and explicit root injection.
///
/// Matching order (most-specific first):
/// 1. `data_dir` or `state_dir` -> `<DATA_DIR>/...`
/// 2. `game_dir` (or structural game markers) -> `<GAME_DIR>/...`
/// 3. `home_dir` (or fallback `/home/<user>`, `/Users/<user>`, `Users\<user>`) -> `<HOME>/...`
/// 4. Unmatched paths -> `path.display().to_string()`
pub fn redact_path_with_roots(path: &Path, roots: &PathRoots) -> String {
    let raw = path.to_string_lossy();
    let parsed = ParsedPath::parse(&raw);

    // 1. data_dir / state_dir (if both match, prefer the longer prefix).
    let data_match = [roots.data_dir.as_deref(), roots.state_dir.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|root| {
            let root_str = root.to_string_lossy();
            let root_parsed = ParsedPath::parse(&root_str);
            parsed
                .strip_prefix(&root_parsed)
                .map(|rest| (root_parsed.segments.len(), rest))
        })
        .max_by_key(|(len, _)| *len);
    if let Some((_, rest)) = data_match {
        return format_placeholder("<DATA_DIR>", rest);
    }

    // 2. Explicit game_dir, then structural Steam / RotMG game markers.
    if let Some(game_dir) = roots.game_dir.as_deref() {
        let root_str = game_dir.to_string_lossy();
        let root_parsed = ParsedPath::parse(&root_str);
        if let Some(rest) = parsed.strip_prefix(&root_parsed) {
            return format_placeholder("<GAME_DIR>", rest);
        }
    }
    if let Some(rest) = match_structural_game_dir(&parsed.segments) {
        return format_placeholder("<GAME_DIR>", rest);
    }

    // 3. Explicit home_dir, then fallback user-home markers.
    if let Some(home_dir) = roots.home_dir.as_deref() {
        let root_str = home_dir.to_string_lossy();
        let root_parsed = ParsedPath::parse(&root_str);
        if let Some(rest) = parsed.strip_prefix(&root_parsed) {
            return format_placeholder("<HOME>", rest);
        }
    }
    if let Some(rest) = match_fallback_home(&parsed) {
        return format_placeholder("<HOME>", rest);
    }

    path.display().to_string()
}

/// Mask a server-provided account ID, keeping at most the last 4 characters.
///
/// Examples: `"12345678901234567"` -> `"acct#..4567"`, `""` / len <= 4 -> `"acct#****"`.
pub fn mask_account_id(id: &str) -> String {
    let count = id.chars().count();
    if count <= 4 {
        return "acct#****".to_string();
    }
    let tail: String = id.chars().skip(count - 4).collect();
    format!("acct#..{tail}")
}

struct ParsedPath<'a> {
    is_windows: bool,
    is_absolute: bool,
    starts_with_slash: bool,
    has_drive: bool,
    segments: Vec<&'a str>,
}

impl<'a> ParsedPath<'a> {
    fn parse(raw: &'a str) -> Self {
        let s = strip_verbatim_prefix(raw);
        let has_drive = starts_with_drive(s);
        let is_windows = has_drive || s.contains('\\');
        let starts_with_slash = s.starts_with('/') || s.starts_with('\\');
        let is_absolute = starts_with_slash || has_drive;
        let segments = s
            .split(['/', '\\'])
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect();
        Self {
            is_windows,
            is_absolute,
            starts_with_slash,
            has_drive,
            segments,
        }
    }

    fn strip_prefix(&self, root: &ParsedPath<'_>) -> Option<&[&'a str]> {
        if root.segments.is_empty()
            || self.is_absolute != root.is_absolute
            || self.segments.len() < root.segments.len()
        {
            return None;
        }
        let case_insensitive = self.is_windows || root.is_windows;
        for (a, b) in self.segments.iter().zip(root.segments.iter()) {
            let eq = if case_insensitive {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            };
            if !eq {
                return None;
            }
        }
        Some(&self.segments[root.segments.len()..])
    }
}

fn strip_verbatim_prefix(raw: &str) -> &str {
    raw.strip_prefix("\\\\?\\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(raw)
}

fn starts_with_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn is_drive_segment(seg: &str) -> bool {
    seg.len() == 2 && starts_with_drive(seg)
}

fn format_placeholder(tag: &str, rest: &[&str]) -> String {
    if rest.is_empty() {
        tag.to_string()
    } else {
        format!("{tag}/{}", rest.join("/"))
    }
}

fn match_structural_game_dir<'a>(segments: &'a [&'a str]) -> Option<&'a [&'a str]> {
    for i in 0..segments.len() {
        if i + 2 < segments.len()
            && segments[i].eq_ignore_ascii_case("steamapps")
            && segments[i + 1].eq_ignore_ascii_case("common")
        {
            return Some(&segments[i + 3..]);
        }
        if i + 1 < segments.len()
            && segments[i].eq_ignore_ascii_case("RealmOfTheMadGod")
            && segments[i + 1].eq_ignore_ascii_case("Production")
        {
            return Some(&segments[i + 2..]);
        }
    }
    None
}

fn match_fallback_home<'a>(parsed: &'a ParsedPath<'a>) -> Option<&'a [&'a str]> {
    let segs = &parsed.segments;
    if !parsed.has_drive && parsed.starts_with_slash && segs.len() >= 2 {
        if segs[0] == "home" || segs[0] == "Users" {
            return Some(&segs[2..]);
        }
    }
    if segs.len() >= 3 && is_drive_segment(segs[0]) && segs[1].eq_ignore_ascii_case("users") {
        return Some(&segs[3..]);
    }
    if segs.len() >= 2 && !parsed.starts_with_slash && segs[0].eq_ignore_ascii_case("users") {
        return Some(&segs[2..]);
    }
    None
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    /// Minimal `tracing::Subscriber` recorder for unit tests (no `tracing-subscriber` dep).
    #[derive(Clone, Default)]
    pub(crate) struct LogRecorder {
        events: Arc<Mutex<Vec<(Level, String)>>>,
    }

    impl LogRecorder {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) fn capture<F: FnOnce()>(&self, f: F) -> Vec<(Level, String)> {
            tracing::subscriber::with_default(self.clone(), f);
            self.events.lock().unwrap().clone()
        }
    }

    struct MessageVisitor {
        message: String,
    }

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            if field.name() == "message" {
                self.message = format!("{value:?}");
            } else if self.message.is_empty() {
                self.message = format!("{}={value:?}", field.name());
            } else {
                self.message
                    .push_str(&format!(" {}={value:?}", field.name()));
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.message = value.to_string();
            } else if self.message.is_empty() {
                self.message = format!("{}={value}", field.name());
            } else {
                self.message.push_str(&format!(" {}={value}", field.name()));
            }
        }
    }

    impl Subscriber for LogRecorder {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = MessageVisitor {
                message: String::new(),
            };
            event.record(&mut visitor);
            self.events
                .lock()
                .unwrap()
                .push((*event.metadata().level(), visitor.message));
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_path_prefers_most_specific_root_over_home() {
        let roots = PathRoots {
            data_dir: Some(PathBuf::from("/home/alice/.local/share/RealmHound")),
            state_dir: Some(PathBuf::from("/home/alice/.local/state/RealmHound")),
            game_dir: Some(PathBuf::from(
                "/home/alice/.local/share/RealmOfTheMadGod/Production",
            )),
            home_dir: Some(PathBuf::from("/home/alice")),
        };

        assert_eq!(
            redact_path_with_roots(
                Path::new("/home/alice/.local/share/RealmHound/assets/ObjectID.list"),
                &roots,
            ),
            "<DATA_DIR>/assets/ObjectID.list"
        );
        assert_eq!(
            redact_path_with_roots(
                Path::new("/home/alice/.local/state/RealmHound/logs/realmhound.log"),
                &roots,
            ),
            "<DATA_DIR>/logs/realmhound.log"
        );
        assert_eq!(
            redact_path_with_roots(
                Path::new("/home/alice/.local/share/RealmOfTheMadGod/Production/RotMG Exalt_Data/resources.assets"),
                &roots,
            ),
            "<GAME_DIR>/RotMG Exalt_Data/resources.assets"
        );
        assert_eq!(
            redact_path_with_roots(Path::new("/home/alice/Desktop/capture.rhcap"), &roots),
            "<HOME>/Desktop/capture.rhcap"
        );
        assert_eq!(
            redact_path_with_roots(Path::new("/opt/realmhound/bin"), &roots),
            "/opt/realmhound/bin"
        );
    }

    #[test]
    fn redact_path_handles_windows_verbatim_case_and_structural_fallbacks() {
        let win_roots = PathRoots {
            data_dir: Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\RealmHound")),
            state_dir: None,
            game_dir: Some(PathBuf::from(
                r"C:\Users\Alice\AppData\Local\RealmOfTheMadGod\Production",
            )),
            home_dir: Some(PathBuf::from(r"C:\Users\Alice")),
        };

        assert_eq!(
            redact_path_with_roots(
                Path::new(r"\\?\c:\users\alice\appdata\local\realmhound\settings.json"),
                &win_roots,
            ),
            "<DATA_DIR>/settings.json"
        );
        assert_eq!(
            redact_path_with_roots(
                Path::new(
                    r"C:\Users\alice\AppData\Local\RealmOfTheMadGod\Production\RotMG Exalt_Data\resources.assets"
                ),
                &win_roots,
            ),
            "<GAME_DIR>/RotMG Exalt_Data/resources.assets"
        );

        let empty_roots = PathRoots::default();
        assert_eq!(
            redact_path_with_roots(Path::new("/home/bob/Documents/notes.txt"), &empty_roots),
            "<HOME>/Documents/notes.txt"
        );
        assert_eq!(
            redact_path_with_roots(Path::new("/Users/carol/Library/Logs/app.log"), &empty_roots),
            "<HOME>/Library/Logs/app.log"
        );
        assert_eq!(
            redact_path_with_roots(Path::new(r"C:\Users\dave\Desktop\shot.png"), &empty_roots),
            "<HOME>/Desktop/shot.png"
        );
        assert_eq!(
            redact_path_with_roots(
                Path::new("/home/bob/.steam/steam/steamapps/common/Realm of the Mad God/RotMG Exalt_Data/resources.assets"),
                &empty_roots,
            ),
            "<GAME_DIR>/RotMG Exalt_Data/resources.assets"
        );
        assert_eq!(
            redact_path_with_roots(Path::new("relative/path.txt"), &empty_roots),
            "relative/path.txt"
        );
    }

    #[test]
    fn mask_account_id_preserves_at_most_last_four_chars() {
        assert_eq!(mask_account_id("12345678901234567"), "acct#..4567");
        assert_eq!(mask_account_id("12345"), "acct#..2345");
        assert_eq!(mask_account_id("1234"), "acct#****");
        assert_eq!(mask_account_id("ab"), "acct#****");
        assert_eq!(mask_account_id(""), "acct#****");
    }
}
