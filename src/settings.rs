//! What the user chose, and what the updater remembers: `name=value` lines in one file.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: u64 = 24 * 60 * 60;

/// How often to look for a newer version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    Day,
    Week,
    Month,
}

impl Period {
    /// In the order the settings show them.
    pub const ALL: [Period; 3] = [Period::Day, Period::Week, Period::Month];

    fn name(self) -> &'static str {
        match self {
            Period::Day => "day",
            Period::Week => "week",
            Period::Month => "month",
        }
    }

    fn length(self) -> Duration {
        Duration::from_secs(match self {
            Period::Day => DAY,
            Period::Week => 7 * DAY,
            Period::Month => 30 * DAY,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// The title bar of the system, above the tabs.
    pub title_bar: bool,
    /// Files opened later become tabs of the window that is already there.
    pub tabs: bool,
    /// Pictures side by side zoom and move together.
    pub linked: bool,
    /// Look for a newer version every `period`.
    pub check: bool,
    pub period: Period,
    /// Install what an automatic check finds.
    pub install: bool,
    /// When the last check got an answer, in seconds since 1970.
    pub checked: Option<u64>,
    /// The newest version that check saw.
    pub found: String,
    /// The user doesn't want to hear about this version.
    pub skipped: String,
    /// The last change couldn't be written, so the file is behind.
    unsaved: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            title_bar: false,
            tabs: true,
            linked: true,
            check: true,
            period: Period::Day,
            install: false,
            checked: None,
            found: String::new(),
            skipped: String::new(),
            unsaved: false,
        }
    }
}

impl Settings {
    pub fn load(file: &Path) -> Self {
        Self::read(file).unwrap_or_default()
    }

    fn read(file: &Path) -> io::Result<Self> {
        match std::fs::read(file) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Changes the file, starting from what it says now: another window may have written it.
    pub fn change(&mut self, file: &Path, change: impl FnOnce(&mut Self)) -> io::Result<()> {
        if !self.unsaved {
            match Self::read(file) {
                Ok(now) => *self = now,
                Err(e) => {
                    change(self);
                    return Err(e);
                }
            }
        }
        change(self);
        let saved = self.write(file);
        self.unsaved = saved.is_err();
        saved
    }

    fn write(&self, file: &Path) -> io::Result<()> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Renamed into place, so nobody ever reads half a file.
        let new = file.with_extension(format!("{}.new", std::process::id()));
        std::fs::write(&new, self.text())?;
        std::fs::rename(&new, file).inspect_err(|_| drop(std::fs::remove_file(&new)))
    }

    /// Anything missing or unreadable keeps its default.
    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for line in text.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let set = |field: &mut bool| {
                if let Ok(value) = value.parse() {
                    *field = value;
                }
            };
            match name.trim() {
                "title_bar" => set(&mut settings.title_bar),
                "tabs" => set(&mut settings.tabs),
                "linked" => set(&mut settings.linked),
                "check" => set(&mut settings.check),
                "install" => set(&mut settings.install),
                "period" => {
                    if let Some(period) = Period::ALL.into_iter().find(|p| p.name() == value) {
                        settings.period = period;
                    }
                }
                "checked" => settings.checked = value.parse().ok(),
                "found" => settings.found = value.into(),
                "skipped" => settings.skipped = value.into(),
                _ => {}
            }
        }
        settings
    }

    fn text(&self) -> String {
        let mut text = format!(
            "title_bar={}\ntabs={}\nlinked={}\ncheck={}\nperiod={}\ninstall={}\n",
            self.title_bar,
            self.tabs,
            self.linked,
            self.check,
            self.period.name(),
            self.install
        );
        if let Some(checked) = self.checked {
            text += &format!("checked={checked}\n");
        }
        for (name, value) in [("found", &self.found), ("skipped", &self.skipped)] {
            if !value.is_empty() {
                text += &format!("{name}={value}\n");
            }
        }
        text
    }

    /// Whether an automatic check is due.
    pub fn due(&self, now: u64) -> bool {
        self.check
            && self.checked.is_none_or(|last| {
                // A clock that was set back would otherwise stop the checks for good.
                last > now || now - last >= self.period.length().as_secs()
            })
    }
}

/// Seconds since 1970.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `$XDG_CONFIG_HOME/viewer/settings.txt`, on Windows too.
pub fn file() -> PathBuf {
    folder(std::env::var_os("XDG_CONFIG_HOME"), &[".config"]).join("settings.txt")
}

/// `$XDG_DATA_HOME/viewer`: the version before the last update.
pub fn data() -> PathBuf {
    folder(std::env::var_os("XDG_DATA_HOME"), &[".local", "share"])
}

/// The specification says to ignore a value that isn't an absolute path.
fn folder(set: Option<OsString>, default: &[&str]) -> PathBuf {
    let base = set.map(PathBuf::from).filter(|base| base.is_absolute());
    base.unwrap_or_else(|| {
        let mut base = std::env::home_dir().unwrap_or_default();
        base.extend(default);
        base
    })
    .join("viewer")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 「設定改存xdg base dir」: up to v0.3.1 they were in %APPDATA% and %LOCALAPPDATA%.
    #[test]
    fn fb20261229c_files_are_in_the_xdg_folders() {
        let home = std::env::home_dir().unwrap();
        if std::env::var_os("XDG_CONFIG_HOME").is_none() {
            let folder = home.join(".config").join("viewer");
            assert_eq!(file(), folder.join("settings.txt"));
        }
        if std::env::var_os("XDG_DATA_HOME").is_none() {
            assert_eq!(data(), home.join(".local").join("share").join("viewer"));
        }
        let elsewhere = std::env::temp_dir();
        for (set, base) in [
            (elsewhere.clone().into_os_string(), elsewhere),
            ("not/absolute".into(), home.join(".config")),
            ("".into(), home.join(".config")),
        ] {
            assert_eq!(folder(Some(set), &[".config"]), base.join("viewer"));
        }
    }

    #[test]
    fn what_is_written_is_read_back() {
        let settings = Settings {
            title_bar: true,
            tabs: false,
            linked: false,
            check: false,
            period: Period::Month,
            install: true,
            checked: Some(1_798_502_400),
            found: "0.4.0".into(),
            skipped: "0.4.0".into(),
            unsaved: false,
        };
        assert_eq!(Settings::parse(&settings.text()), settings);
        assert_eq!(
            Settings::parse(&Settings::default().text()),
            Settings::default()
        );
    }

    #[test]
    fn a_damaged_file_keeps_the_defaults_for_what_is_damaged() {
        let text =
            "tabs=maybe\nperiod=week\nchecked=yesterday\n\u{fffd}=\nnothing\ntitle_bar = true\r\n";
        let expected = Settings {
            title_bar: true,
            period: Period::Week,
            ..Default::default()
        };
        assert_eq!(Settings::parse(text), expected);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        assert!(settings.change(dir.path(), |s| s.tabs = false).is_err());
        assert!(!settings.tabs, "this window still does as told");
        assert!(dir.path().is_dir());
    }

    #[test]
    fn what_could_not_be_written_is_written_with_the_next_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.txt");
        let new = file.with_extension(format!("{}.new", std::process::id()));
        std::fs::create_dir(&new).unwrap();
        let mut settings = Settings::default();
        assert!(settings.change(&file, |s| s.tabs = false).is_err());
        std::fs::remove_dir(&new).unwrap();
        settings.change(&file, |s| s.title_bar = true).unwrap();
        let read = Settings::load(&file);
        assert!(!read.tabs && read.title_bar);
    }

    #[test]
    fn a_change_keeps_what_another_window_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("viewer/settings.txt");
        let mut first = Settings::load(&file);
        let mut second = Settings::load(&file);
        first.change(&file, |s| s.tabs = false).unwrap();
        second.change(&file, |s| s.title_bar = true).unwrap();
        assert_eq!(Settings::load(&file), second);
        assert!(!second.tabs && second.title_bar);
        let files = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1, "no temporary file is left");
    }

    #[test]
    fn a_check_is_due_once_per_period() {
        let now = 1_798_502_400;
        let mut settings = Settings::default();
        assert!(settings.due(now), "never checked");
        settings.checked = Some(now - DAY + 1);
        assert!(!settings.due(now));
        settings.checked = Some(now - DAY);
        assert!(settings.due(now));
        settings.period = Period::Week;
        assert!(!settings.due(now));
        settings.checked = Some(now + 5 * DAY);
        assert!(settings.due(now), "the clock was set back");
        settings.check = false;
        assert!(!settings.due(now), "switched off");
    }
}
