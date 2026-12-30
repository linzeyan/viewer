//! Newer versions, from the releases on GitHub.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::pane::Pane;
use crate::settings::{self, Settings};
use crate::{App, UpdateView, new_window, with_app};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Can be changed when building, to try an update without GitHub.
const RELEASES: &str = match option_env!("VIEWER_RELEASES") {
    Some(releases) => releases,
    None => "https://github.com/linzeyan/viewer/releases",
};
/// Far more than a release has, in bytes: a server that sends something else must not fill the
/// memory.
const LIST_LIMIT: usize = 64 << 10;
const PROGRAM_LIMIT: usize = 100 << 20;
/// The picture comes first.
const FIRST: Duration = Duration::from_secs(5);
/// How often a window that stays open looks whether a check is due.
const AGAIN: Duration = Duration::from_secs(60 * 60);

/// Held while the program is being replaced.
static REPLACING: Mutex<()> = Mutex::new(());

/// Waits for a replacement under way, and lets no other begin: the process is about to end, and
/// between two steps there is no program at its place.
pub fn finish() {
    std::mem::forget(REPLACING.lock());
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Stage {
    #[default]
    Idle,
    /// What is going on, and how much of it is done.
    Working(String, f32),
    /// This version is used from the next start on.
    Installed(String),
    Failed(String),
}

#[derive(Default)]
pub struct Updates {
    stage: Stage,
    timer: slint::Timer,
}

impl App {
    pub fn start_updates(&mut self) {
        let data = self.data.clone();
        slint::Timer::single_shot(FIRST, || {
            thread::spawn(move || {
                if let (Ok(exe), Ok(_only)) = (std::env::current_exe(), system::lock(&data)) {
                    tidy(&exe);
                }
            });
            with_app(App::check_if_due);
        });
        self.updates
            .timer
            .start(slint::TimerMode::Repeated, AGAIN, || {
                with_app(App::check_if_due);
            });
    }

    /// The automatic check. It stays quiet when it fails: the next one may work.
    pub fn check_if_due(&mut self) {
        let latest = Settings::load(&self.settings_file);
        if !cfg!(windows) {
            return;
        }
        if latest.due(settings::now()) {
            self.check(false);
        } else if latest.check {
            // What the last check found may not have been installed: the window was closed first.
            self.settings.found = latest.found;
            self.settings.skipped = latest.skipped;
            self.install_unasked();
        }
    }

    fn install_unasked(&mut self) {
        let Settings {
            install,
            found,
            skipped,
            ..
        } = &self.settings;
        if *install && found != skipped && newer(found, VERSION) && manager().is_none() {
            self.update_now();
        }
    }

    pub fn check_now(&mut self) {
        self.check(true);
    }

    fn check(&mut self, asked: bool) {
        if matches!(self.updates.stage, Stage::Working(..) | Stage::Installed(_)) {
            return;
        }
        self.set_stage(Stage::Working("正在檢查…".into(), 0.0));
        in_background(
            || newest(RELEASES).map(|release| release.version),
            move |app, result| app.on_checked(result, asked),
        );
    }

    fn on_checked(&mut self, result: Result<String, String>, asked: bool) {
        self.set_stage(Stage::Idle);
        match result {
            Ok(version) => {
                let saved = self.try_settings(|s| {
                    s.checked = Some(settings::now());
                    s.found = version.clone();
                });
                if asked {
                    self.show_unsaved(saved);
                } else {
                    self.install_unasked();
                }
            }
            Err(why) if asked => self.set_stage(Stage::Failed(why)),
            Err(_) => {}
        }
    }

    pub fn update_now(&mut self) {
        if matches!(self.updates.stage, Stage::Working(..) | Stage::Installed(_)) {
            return;
        }
        let version = self.settings.found.clone();
        let progress = move |done: f32| {
            let text = format!("正在下載 {version}… {:.0}%", done * 100.0);
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.set_stage(Stage::Working(text, done.max(0.001))));
            });
        };
        progress(0.0);
        self.set_stage(Stage::Working("正在下載…".into(), 0.001));
        let data = self.data.clone();
        in_background(
            move || {
                let exe = std::env::current_exe().map_err(|e| format!("找不到程式的位置：{e}"))?;
                update(RELEASES, &exe, &data, VERSION, &progress)
            },
            App::on_installed,
        );
    }

    fn on_installed(&mut self, result: Result<String, String>) {
        self.set_stage(match result {
            Ok(version) => Stage::Installed(version),
            Err(why) => Stage::Failed(why),
        });
    }

    pub fn skip_update(&mut self) {
        self.change_settings(|s| s.skipped = s.found.clone());
    }

    /// Back to the version before the last update, which is then the one not to hear about.
    pub fn go_back(&mut self) {
        let Some((version, file)) = previous(&self.data) else {
            return;
        };
        self.set_stage(Stage::Working(format!("正在換回 {version}…"), 0.0));
        let data = self.data.clone();
        in_background(
            move || {
                let exe = std::env::current_exe().map_err(|e| format!("找不到程式的位置：{e}"))?;
                go_back(&exe, &data, &file).map(|()| version)
            },
            |app, result| {
                if result.is_ok() {
                    app.change_settings(|s| {
                        // The user may have skipped a later one already.
                        if !newer(&s.skipped, VERSION) {
                            s.skipped = VERSION.into();
                        }
                    });
                }
                app.on_installed(result);
            },
        );
    }

    /// Opens the same files with the version that is on the disk now.
    pub fn restart(&mut self) {
        // Windows takes at most 32,767 characters.
        let mut length = 0;
        let mut paths: Vec<&Path> = self
            .tabs
            .iter()
            .map(|pane| pane.path())
            .take_while(|path| {
                length += path.as_os_str().len() + 3;
                length < 30_000
            })
            .collect();
        // A file that has a tab already brings that tab to the front.
        paths.extend(self.tabs.get(self.tabs.active()).map(Pane::path));
        match new_window(paths) {
            Ok(new) => {
                system::wait_for_window(&new);
                self.close_window();
            }
            Err(e) => self.set_stage(Stage::Failed(format!("無法重新啟動：{e}"))),
        }
    }

    fn set_stage(&mut self, stage: Stage) {
        self.updates.stage = stage;
        self.show_updates();
    }

    pub fn show_updates(&self) {
        let (stage, settings) = (&self.updates.stage, &self.settings);
        let installed = matches!(stage, Stage::Installed(_));
        let found = Some(&settings.found).filter(|found| newer(found, VERSION) && !installed);
        let skipped = found.is_some_and(|found| *found == settings.skipped);
        let ui = &self.screen.ui;
        ui.set_news(installed || found.is_some() && !skipped);
        if !ui.get_settings_open() {
            return;
        }
        let (busy, progress) = match stage {
            Stage::Working(_, progress) => (true, *progress),
            _ => (false, 0.0),
        };
        ui.set_update(UpdateView {
            version: VERSION.into(),
            status: status(stage, settings, settings::now()).into(),
            busy,
            progress,
            failed: matches!(stage, Stage::Failed(_)),
            found: found.cloned().unwrap_or_default().into(),
            skipped,
            installed,
            previous: previous(&self.data)
                .filter(|_| manager().is_none())
                .map_or_else(String::new, |(version, _)| version)
                .into(),
            command: manager().unwrap_or_default().into(),
            notes_url: format!("{RELEASES}/tag/v{}", settings.found).into(),
        });
    }
}

/// Runs `work` on a thread of its own and gives the result to the window.
fn in_background(
    work: impl FnOnce() -> Result<String, String> + Send + 'static,
    then: impl FnOnce(&mut App, Result<String, String>) + Send + 'static,
) {
    thread::spawn(move || {
        let result = work();
        let _ = slint::invoke_from_event_loop(move || with_app(|app| then(app, result)));
    });
}

fn status(stage: &Stage, settings: &Settings, now: u64) -> String {
    let news = newer(&settings.found, VERSION);
    let found = &settings.found;
    match stage {
        Stage::Working(what, _) => what.clone(),
        Stage::Installed(version) => format!("{version} 裝好了，重新啟動後使用。"),
        Stage::Failed(why) => why.clone(),
        Stage::Idle if news && *found == settings.skipped => {
            format!("有新版 {found}，你選擇略過。")
        }
        Stage::Idle => {
            let Some(checked) = settings.checked else {
                return "還沒檢查過更新。".into();
            };
            let known = if news {
                format!("有新版 {found}")
            } else {
                "已經是最新版".into()
            };
            format!("{known}，{}檢查。", ago(now.saturating_sub(checked)))
        }
    }
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "剛剛".into(),
        60..3600 => format!("{} 分鐘前", seconds / 60),
        3600..86400 => format!("{} 小時前", seconds / 3600),
        _ => format!("{} 天前", seconds / 86400),
    }
}

/// How to update when a package manager put the program there: it keeps its own record of the
/// version, so the file must not change behind its back.
fn manager() -> Option<&'static str> {
    managed(std::env::current_exe().ok()?.parent()?)
}

fn managed(folder: &Path) -> Option<&'static str> {
    // Scoop writes two files next to every program it installs; newer versions name them so.
    let both = |start: &str| {
        ["install.json", "manifest.json"]
            .iter()
            .all(|end| folder.join(format!("{start}{end}")).exists())
    };
    (both("") || both("scoop-")).then_some("scoop update viewer")
}

struct Release {
    version: String,
    sha256: String,
}

fn newest(releases: &str) -> Result<Release, String> {
    let list = system::fetch(
        &format!("{releases}/latest/download/latest.txt"),
        LIST_LIMIT,
        &|_| {},
    )?;
    parse(&String::from_utf8_lossy(&list))
        .ok_or("這次發行的 latest.txt 不完整，請稍後再試。".into())
}

/// Puts the newest version in the place of `exe`, which is `now`. A program that is running goes
/// on as it is. The version before stays in `data`.
fn update(
    releases: &str,
    exe: &Path,
    data: &Path,
    now: &str,
    progress: &dyn Fn(f32),
) -> Result<String, String> {
    let _only = system::lock(data)?;
    let Release { version, sha256 } = newest(releases)?;
    if !newer(&version, now) {
        return Err(format!("{now} 已經是最新版。"));
    }
    let current = fs::read(exe).map_err(|e| format!("無法讀取 {}：{e}", exe.display()))?;
    // Another window may have installed it already.
    if system::sha256(&current) != sha256 {
        can_replace(exe).map_err(|e| cannot_write(exe, &e))?;
        let program = system::fetch(
            &format!("{releases}/download/v{version}/{}", asset(&version)),
            PROGRAM_LIMIT,
            progress,
        )?;
        if system::sha256(&program) != sha256 {
            return Err("下載的檔案和發行的不同，沒有安裝。請再試一次。".into());
        }
        // The file may be newer than the program that is running.
        let old = system::file_version(exe).unwrap_or_else(|| now.into());
        let last =
            keep(data, &old, &current).map_err(|e| format!("無法保留目前的版本，沒有安裝：{e}"))?;
        replace(exe, &program).map_err(|e| cannot_write(exe, &e))?;
        for (_, other) in kept(data).into_iter().filter(|(_, other)| *other != last) {
            let _ = fs::remove_file(other);
        }
    }
    Ok(version)
}

fn go_back(exe: &Path, data: &Path, previous: &Path) -> Result<(), String> {
    let _only = system::lock(data)?;
    let program = fs::read(previous).map_err(|e| format!("讀不到上一版：{e}"))?;
    replace(exe, &program).map_err(|e| cannot_write(exe, &e))?;
    let _ = fs::remove_file(previous);
    Ok(())
}

fn cannot_write(exe: &Path, e: &io::Error) -> String {
    let folder = exe.parent().unwrap_or(exe).display();
    format!("無法換掉 {folder} 裡的 Viewer：{e}")
}

/// The file of a release that is the program.
fn asset(version: &str) -> String {
    format!("viewer-{version}-windows-x64.exe")
}

fn keep(data: &Path, version: &str, program: &[u8]) -> io::Result<PathBuf> {
    fs::create_dir_all(data)?;
    let file = data.join(format!("viewer-{version}.exe"));
    let new = data.join("previous.new");
    write(&new, program)?;
    fs::rename(&new, &file)?;
    Ok(file)
}

/// The version to go back to.
fn previous(data: &Path) -> Option<(String, PathBuf)> {
    kept(data)
        .into_iter()
        .filter(|(version, _)| newer(VERSION, version))
        .max_by_key(|(version, _)| parts(version))
}

fn kept(data: &Path) -> Vec<(String, PathBuf)> {
    let files = fs::read_dir(data)
        .into_iter()
        .flatten()
        .flatten()
        .map(|file| file.path());
    files
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            let version = name.strip_prefix("viewer-")?.strip_suffix(".exe")?;
            parts(version)?;
            Some((version.to_string(), path))
        })
        .collect()
}

/// Fails before anything is downloaded.
fn can_replace(exe: &Path) -> io::Result<()> {
    let new = beside(exe, ".new");
    File::create(&new)?;
    fs::remove_file(new)
}

/// Windows lets a running program be renamed but not overwritten.
fn replace(exe: &Path, program: &[u8]) -> io::Result<()> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let [new, old] = [".new", &format!(".{time}.old")].map(|end| beside(exe, end));
    let _replacing = REPLACING.lock().unwrap_or_else(PoisonError::into_inner);
    let swap = || {
        write(&new, program)?;
        fs::rename(exe, &old)?;
        fs::rename(&new, exe).map_err(|e| match fs::rename(&old, exe) {
            Ok(()) => e,
            Err(_) => io::Error::other(format!("{e} 原來的程式現在是 {}。", old.display())),
        })
    };
    swap().inspect_err(|_| {
        if exe.exists() {
            let _ = fs::remove_file(&new);
        }
    })
}

fn write(file: &Path, data: &[u8]) -> io::Result<()> {
    let mut written = File::create(file)?;
    written.write_all(data)?;
    // Or it could be empty if the computer is switched off now.
    written.sync_all()
}

fn beside(exe: &Path, end: &str) -> PathBuf {
    let mut name = OsString::from(exe.file_name().unwrap_or_default());
    name.push(end);
    exe.with_file_name(name)
}

/// Removes what earlier updates replaced. What is still running stays until the next time.
fn tidy(exe: &Path) {
    let (Some(folder), Some(name)) = (exe.parent(), exe.file_name()) else {
        return;
    };
    let name = name.to_string_lossy();
    for file in fs::read_dir(folder).into_iter().flatten().flatten() {
        let other = file.file_name().to_string_lossy().into_owned();
        let time = other
            .strip_prefix(name.as_ref())
            .and_then(|end| end.strip_prefix('.'))
            .and_then(|end| end.strip_suffix(".old"));
        if time.is_some_and(|time| time.parse::<u64>().is_ok()) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// `latest.txt` of a release: the version, then a line `sha256  name` for every file.
fn parse(text: &str) -> Option<Release> {
    let (first, sums) = text.split_once('\n')?;
    let version = first.trim();
    parts(version)?;
    let name = asset(version);
    let mut lines = sums.lines().filter_map(|line| line.split_once("  "));
    let (sha256, _) = lines.find(|(_, file)| *file == name)?;
    Some(Release {
        version: version.into(),
        sha256: sha256.into(),
    })
}

fn newer(version: &str, than: &str) -> bool {
    parts(version).is_some_and(|version| Some(version) > parts(than))
}

fn parts(version: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

#[cfg(windows)]
mod system {
    use std::fs::{File, OpenOptions};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::process::Child;
    use std::ptr::{null, null_mut};

    /// How long a server may take for its next answer, in milliseconds.
    const TIMEOUT: u32 = if cfg!(test) { 1000 } else { 30_000 };

    use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, GetLastError};
    use windows_sys::Win32::Networking::WinInet::*;
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_DELETE_ON_CLOSE, GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO,
        VerQueryValueW,
    };
    use windows_sys::Win32::System::Threading::WaitForInputIdle;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// Only one window at a time gets this file. Windows removes it with the window.
    pub fn lock(data: &Path) -> Result<File, String> {
        let cannot = |e: std::io::Error| format!("無法寫入 {}：{e}", data.display());
        std::fs::create_dir_all(data).map_err(cannot)?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        options.open(data.join("update.lock")).map_err(|e| {
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                "另一個 Viewer 視窗正在更新。".into()
            } else {
                cannot(e)
            }
        })
    }

    /// With the proxy and the certificates of Windows. Gives up after `limit` bytes. `progress`
    /// gets 0 to 1.
    pub fn fetch(url: &str, limit: usize, progress: &dyn Fn(f32)) -> Result<Vec<u8>, String> {
        // Never what Windows kept of an earlier answer.
        let flags = INTERNET_FLAG_RELOAD
            | INTERNET_FLAG_NO_CACHE_WRITE
            | INTERNET_FLAG_NO_COOKIES
            | INTERNET_FLAG_NO_UI;
        // SAFETY: the strings end in 0 and outlive the calls; both handles are closed once, and
        // a null handle only makes the calls fail.
        unsafe {
            let internet = InternetOpenW(
                wide("Viewer").as_ptr(),
                INTERNET_OPEN_TYPE_PRECONFIG,
                null(),
                null(),
                0,
            );
            let (timeout, length) = (TIMEOUT, size_of::<u32>() as u32);
            for option in [
                INTERNET_OPTION_CONNECT_TIMEOUT,
                INTERNET_OPTION_SEND_TIMEOUT,
                INTERNET_OPTION_RECEIVE_TIMEOUT,
            ] {
                InternetSetOptionW(internet, option, (&raw const timeout).cast(), length);
            }
            let request = InternetOpenUrlW(internet, wide(url).as_ptr(), null(), 0, flags, 0);
            let answer = read(request, limit, progress);
            InternetCloseHandle(request);
            InternetCloseHandle(internet);
            answer
        }
    }

    unsafe fn read(
        request: *const std::ffi::c_void,
        limit: usize,
        progress: &dyn Fn(f32),
    ) -> Result<Vec<u8>, String> {
        let failed = || {
            let code = unsafe { GetLastError() };
            Err(format!("連不到 GitHub，請檢查網路後再試（錯誤 {code}）。"))
        };
        let number = |what: u32| {
            let (mut value, mut length) = (0u32, size_of::<u32>() as u32);
            let what = what | HTTP_QUERY_FLAG_NUMBER;
            let ok = unsafe {
                HttpQueryInfoW(
                    request,
                    what,
                    (&raw mut value).cast(),
                    &mut length,
                    null_mut(),
                )
            };
            (ok != 0).then_some(value)
        };
        if request.is_null() {
            return failed();
        }
        match number(HTTP_QUERY_STATUS_CODE) {
            Some(200) => {}
            Some(404) => return Err("GitHub 上找不到發行的檔案，請稍後再試。".into()),
            Some(status) => return Err(format!("GitHub 回應錯誤 {status}，請稍後再試。")),
            None => return failed(),
        }
        let total = number(HTTP_QUERY_CONTENT_LENGTH).unwrap_or(0);
        let (mut data, mut piece) = (Vec::new(), vec![0u8; 64 * 1024]);
        let mut percent = 0;
        loop {
            let mut got = 0;
            let ok = unsafe {
                InternetReadFile(
                    request,
                    piece.as_mut_ptr().cast(),
                    piece.len() as u32,
                    &mut got,
                )
            };
            if ok == 0 {
                return failed();
            }
            if got == 0 {
                return Ok(data);
            }
            data.extend_from_slice(&piece[..got as usize]);
            if data.len() > limit {
                return Err("收到的檔案太大，不是 Viewer 的發行檔，請稍後再試。".into());
            }
            if total > 0 {
                let now = data.len() as u64 * 100 / total as u64;
                if now > percent {
                    percent = now;
                    progress(now.min(100) as f32 / 100.0);
                }
            }
        }
    }

    pub fn sha256(data: &[u8]) -> String {
        let (mut sum, length) = ([0u8; 32], data.len() as u32);
        let (kind, out) = (BCRYPT_SHA256_ALG_HANDLE, sum.as_mut_ptr());
        // SAFETY: both buffers are as long as they are said to be.
        let status = unsafe { BCryptHash(kind, null(), 0, data.as_ptr(), length, out, 32) };
        assert_eq!(status, 0, "SHA-256");
        sum.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The version Explorer shows for a program.
    pub fn file_version(exe: &Path) -> Option<String> {
        let name: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `info` is as large as Windows asked for, and `fixed` points into it.
        unsafe {
            let size = GetFileVersionInfoSizeW(name.as_ptr(), null_mut());
            let mut info = vec![0u8; size as usize];
            let (mut fixed, mut length) = (null_mut(), 0);
            if size == 0
                || GetFileVersionInfoW(name.as_ptr(), 0, size, info.as_mut_ptr().cast()) == 0
                || VerQueryValueW(
                    info.as_ptr().cast(),
                    wide("\\").as_ptr(),
                    &mut fixed,
                    &mut length,
                ) == 0
                || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
            {
                return None;
            }
            let fixed = fixed.cast::<VS_FIXEDFILEINFO>().read_unaligned();
            let (high, low) = (fixed.dwFileVersionMS, fixed.dwFileVersionLS);
            Some(format!("{}.{}.{}", high >> 16, high & 0xffff, low >> 16))
        }
    }

    /// Until the new window is there: it can only come to the front while this one still is.
    pub fn wait_for_window(child: &Child) {
        // SAFETY: the handle belongs to `child`.
        unsafe { WaitForInputIdle(child.as_raw_handle(), 5000) };
    }
}

/// Only Windows has releases.
#[cfg(not(windows))]
mod system {
    use std::path::Path;

    const NO: &str = "只有 Windows 版能更新。";

    pub fn lock(_: &Path) -> Result<std::fs::File, String> {
        Err(NO.into())
    }

    pub fn fetch(_: &str, _: usize, _: &dyn Fn(f32)) -> Result<Vec<u8>, String> {
        Err(NO.into())
    }

    pub fn sha256(_: &[u8]) -> String {
        String::new()
    }

    pub fn file_version(_: &Path) -> Option<String> {
        None
    }

    pub fn wait_for_window(_: &std::process::Child) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_version_is_newer_and_nonsense_is_not() {
        assert!(newer("0.10.0", "0.9.12") && newer("1.0.0", "0.10.0"));
        assert!(!newer("0.3.0", "0.3.0") && !newer("0.2.9", "0.3.0"));
        for text in ["", "1.2", "1.2.3.4", "1.2.x", "v1.2.3", "1.2.-3"] {
            assert!(!newer(text, "0.0.0"), "{text}");
        }
    }

    #[test]
    fn a_list_needs_the_program_of_its_version() {
        let list = "0.4.0\naa  viewer-0.3.0-windows-x64.exe\nbb  viewer-0.4.0-windows-x64.exe\n";
        let release = parse(list).unwrap();
        assert_eq!(
            (release.version.as_str(), release.sha256.as_str()),
            ("0.4.0", "bb")
        );
        assert!(parse(&list.replace("bb  viewer-0.4.0", "bb  viewer-0.4.1")).is_none());
        assert!(parse("<!DOCTYPE html>\n<html>\n").is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn the_last_version_before_this_one_is_the_one_to_go_back_to() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("Viewer");
        assert_eq!(previous(&data), None);
        keep(&data, "0.0.10", b"ten").unwrap();
        keep(&data, "0.0.9", b"nine").unwrap();
        // This version, from an update that failed after it was kept.
        keep(&data, VERSION, b"now").unwrap();
        fs::write(data.join("viewer-notes.exe"), b"not ours").unwrap();
        let file = data.join("viewer-0.0.10.exe");
        assert_eq!(fs::read(&file).unwrap(), b"ten");
        assert_eq!(previous(&data), Some(("0.0.10".into(), file)));
    }

    #[test]
    fn a_program_that_cannot_be_replaced_stays() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("viewer.exe");
        fs::write(&exe, b"old").unwrap();
        // Nothing can be renamed over a folder.
        fs::create_dir(beside(&exe, ".new")).unwrap();
        assert!(can_replace(&exe).is_err());
        assert!(replace(&exe, b"new").is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn there_is_no_going_back_to_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        keep(dir.path(), "99.0.0", b"").unwrap();
        assert_eq!(previous(dir.path()), None);
    }

    #[test]
    fn a_program_scoop_installed_is_left_to_scoop() {
        for start in ["", "scoop-"] {
            let dir = tempfile::tempdir().unwrap();
            let add = |name| fs::write(dir.path().join(format!("{start}{name}")), "{}").unwrap();
            add("manifest.json");
            assert_eq!(
                managed(dir.path()),
                None,
                "any folder can have one of these"
            );
            add("install.json");
            assert_eq!(managed(dir.path()), Some("scoop update viewer"));
        }
    }

    #[test]
    fn the_status_says_what_the_user_can_do() {
        let mut settings = Settings::default();
        let text = |settings: &Settings| status(&Stage::Idle, settings, 1_000_000);
        assert_eq!(text(&settings), "還沒檢查過更新。");
        settings.checked = Some(1_000_000 - 3 * 3600);
        settings.found = VERSION.into();
        assert_eq!(text(&settings), "已經是最新版，3 小時前檢查。");
        settings.found = "99.0.0".into();
        assert_eq!(text(&settings), "有新版 99.0.0，3 小時前檢查。");
        settings.skipped = "99.0.0".into();
        assert_eq!(text(&settings), "有新版 99.0.0，你選擇略過。");
        settings.found = "99.0.1".into();
        assert_eq!(
            text(&settings),
            "有新版 99.0.1，3 小時前檢查。",
            "a later one is news again"
        );
        // The clock was set back since.
        settings.found = VERSION.into();
        settings.checked = Some(2_000_000);
        assert_eq!(text(&settings), "已經是最新版，剛剛檢查。");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;

    /// Answers like GitHub does, and keeps what it was asked for.
    #[derive(Clone, Default)]
    struct Releases(Arc<Mutex<Kept>>);

    #[derive(Default)]
    struct Kept {
        files: HashMap<String, Vec<u8>>,
        asked: Vec<String>,
    }

    impl Releases {
        /// Promises more than it sends, and stays silent then.
        fn stalling() -> String {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.local_addr().unwrap());
            thread::spawn(move || {
                let mut streams = Vec::new();
                for mut stream in server.incoming().flatten() {
                    let _ =
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0.2.0");
                    streams.push(stream);
                }
            });
            url
        }

        fn start(&self) -> String {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.local_addr().unwrap());
            let releases = self.clone();
            thread::spawn(move || {
                for mut stream in server.incoming().flatten() {
                    let mut lines = BufReader::new(stream.try_clone().unwrap())
                        .lines()
                        .map_while(Result::ok);
                    let first = lines.next().unwrap_or_default();
                    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
                    lines.find(|line| line.is_empty());
                    let mut kept = releases.0.lock().unwrap();
                    let (head, body) = match (path.as_str(), kept.files.get(&path)) {
                        ("/latest/download/latest.txt", _) => {
                            ("302 Found\r\nLocation: /list", Vec::new())
                        }
                        (_, Some(body)) => ("200 OK\r\nCache-Control: max-age=600", body.clone()),
                        _ => (
                            "404 Not Found\r\nContent-Type: text/html",
                            b"<html>".to_vec(),
                        ),
                    };
                    kept.asked.push(path);
                    let head = format!(
                        "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&[head.as_bytes(), &body].concat());
                }
            });
            url
        }

        fn publish(&self, version: &str, program: &[u8]) {
            let list = format!(
                "{version}\n{}  {}\n",
                system::sha256(program),
                asset(version)
            );
            self.set(&format!("/download/v{version}/{}", asset(version)), program);
            self.set("/list", list.as_bytes());
        }

        fn set(&self, path: &str, body: &[u8]) {
            self.0
                .lock()
                .unwrap()
                .files
                .insert(path.into(), body.into());
        }

        fn downloads(&self) -> usize {
            let asked = std::mem::take(&mut self.0.lock().unwrap().asked);
            asked
                .iter()
                .filter(|path| path.starts_with("/download/"))
                .count()
        }
    }

    struct Installed {
        dir: tempfile::TempDir,
        exe: PathBuf,
        data: PathBuf,
    }

    impl Installed {
        fn new(program: &[u8]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("我的 程式");
            fs::create_dir(&folder).unwrap();
            // The name a downloaded release has.
            let exe = folder.join("viewer-0.1.0-windows-x64.exe");
            fs::write(&exe, program).unwrap();
            Self {
                data: dir.path().join("data"),
                exe,
                dir,
            }
        }

        fn files(&self) -> usize {
            fs::read_dir(self.exe.parent().unwrap()).unwrap().count()
        }
    }

    #[test]
    fn a_newer_version_replaces_a_program_that_is_running_and_can_be_undone() {
        let cmd = fs::read(r"C:\Windows\System32\cmd.exe").unwrap();
        let (releases, installed) = (Releases::default(), Installed::new(&cmd));
        let url = releases.start();
        let mut running = Command::new(&installed.exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let seen = RefCell::new(Vec::new());
        let progress = |done: f32| seen.borrow_mut().push(done);
        let update = || update(&url, &installed.exe, &installed.data, "0.1.0", &progress);

        releases.publish("0.1.0", b"same version");
        assert!(update().unwrap_err().contains("已經是最新版"));
        let program = vec![7u8; 1 << 20];
        releases.publish("0.2.0", &program);
        assert_eq!(
            newest(&url).unwrap().version,
            "0.2.0",
            "not what it was told before"
        );
        assert_eq!(releases.downloads(), 0);

        assert_eq!(update(), Ok("0.2.0".into()));
        assert_eq!(releases.downloads(), 1);
        assert_eq!(fs::read(&installed.exe).unwrap(), program);
        assert_eq!(seen.borrow().last(), Some(&1.0));
        assert!(seen.borrow().is_sorted());
        assert!(running.try_wait().unwrap().is_none(), "it goes on");
        assert_eq!(update(), Ok("0.2.0".into()), "from another old window");
        assert_eq!(releases.downloads(), 0);

        // What is kept is named after the file's own version, here that of cmd.exe.
        let [(_, before)] = &kept(&installed.data)[..] else {
            panic!("one is kept")
        };
        assert_eq!(fs::read(before).unwrap(), cmd);

        tidy(&installed.exe);
        assert_eq!(installed.files(), 2, "the one that is running stays");
        running.kill().unwrap();
        running.wait().unwrap();
        go_back(&installed.exe, &installed.data, before).unwrap();
        assert_eq!(fs::read(&installed.exe).unwrap(), cmd);
        assert!(kept(&installed.data).is_empty());
        // Windows lets go of a program's file a little after the program has ended.
        let until = Instant::now() + Duration::from_secs(10);
        while installed.files() > 1 && Instant::now() < until {
            tidy(&installed.exe);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(installed.files(), 1);
        drop(installed.dir);
    }

    #[test]
    fn nothing_changes_when_an_update_fails() {
        let (releases, installed) = (Releases::default(), Installed::new(b"old"));
        let url = releases.start();
        let fails = |url: &str, why: &str| {
            let result = update(url, &installed.exe, &installed.data, "0.1.0", &|_| {});
            assert!(
                matches!(&result, Err(said) if said.contains(why)),
                "{result:?}"
            );
            assert_eq!(
                (installed.files(), fs::read(&installed.exe).unwrap()),
                (1, b"old".into())
            );
        };
        fails(&url, "找不到發行的檔案");
        releases.publish("0.2.0", b"new");
        let program = format!("/download/v0.2.0/{}", asset("0.2.0"));
        releases.set(&program, b"ne");
        fails(&url, "和發行的不同");
        releases.0.lock().unwrap().files.remove(&program);
        fails(&url, "找不到發行的檔案");
        releases.set("/list", b"<html>");
        fails(&url, "latest.txt 不完整");
        let other = system::lock(&installed.data).unwrap();
        fails(&url, "正在更新");
        drop(other);
        fails("http://127.0.0.1:1", "連不到 GitHub");
        fails(&Releases::stalling(), "連不到 GitHub");
    }

    /// fb20261230b: whatever the server sent was kept in memory until it ended, 2 GB too.
    #[test]
    fn fb20261230b_an_answer_far_too_large_is_refused() {
        let (releases, installed) = (Releases::default(), Installed::new(b"old"));
        let url = releases.start();
        let update = || update(&url, &installed.exe, &installed.data, "0.1.0", &|_| {});
        releases.set("/list", &vec![b'0'; 1 << 20]);
        let list = update().unwrap_err();
        releases.publish("0.2.0", &vec![7; 101 << 20]);
        let program = update().unwrap_err();
        assert!(
            [&list, &program].iter().all(|why| why.contains("太大")),
            "{list} {program}"
        );
        assert_eq!(fs::read(&installed.exe).unwrap(), b"old");
        assert_eq!(installed.files(), 1);
    }

    #[test]
    fn one_earlier_version_is_kept_and_only_a_finished_update_drops_the_one_before() {
        let (releases, installed) = (Releases::default(), Installed::new(b"0.3"));
        let url = releases.start();
        let update = || update(&url, &installed.exe, &installed.data, "0.0.3", &|_| {});
        keep(&installed.data, "0.0.2", b"0.2").unwrap();
        releases.publish("0.0.4", b"0.4");
        let versions = || {
            let mut versions: Vec<_> = kept(&installed.data).into_iter().map(|k| k.0).collect();
            versions.sort();
            versions
        };

        let busy = beside(&installed.exe, ".new");
        fs::create_dir(&busy).unwrap();
        assert!(update().unwrap_err().contains("無法換掉"));
        assert_eq!(releases.downloads(), 0, "it says so before the download");
        assert_eq!(versions(), ["0.0.2"]);
        fs::remove_dir(&busy).unwrap();

        assert_eq!(update(), Ok("0.0.4".into()));
        assert_eq!(versions(), ["0.0.3"]);
        assert_eq!(fs::read(&installed.exe).unwrap(), b"0.4");
    }

    /// How a server misbehaves.
    #[derive(Clone, Copy, Debug)]
    enum Bad {
        /// A quarter of a second between the pieces.
        Slow,
        /// Closes the connection halfway.
        CutOff,
        /// 2 GB, and says so.
        Huge,
        /// 2 GB without saying so.
        Endless,
        Refuses,
    }

    /// Answers one request like `bad` with `body`, and returns how much was taken.
    fn misbehave(stream: &mut std::net::TcpStream, bad: Bad, body: &[u8]) -> u64 {
        const HUGE: u64 = 2 << 30;
        let (status, length) = match bad {
            Bad::Refuses => ("503 Service Unavailable", 0),
            Bad::Huge | Bad::Endless => ("200 OK", HUGE),
            Bad::Slow | Bad::CutOff => ("200 OK", body.len() as u64),
        };
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        if !matches!(bad, Bad::Endless) {
            head += &format!("Content-Length: {length}\r\n");
        }
        let _ = stream.write_all((head + "\r\n").as_bytes());
        let pieces: Box<dyn Iterator<Item = &[u8]>> = match bad {
            Bad::Refuses => Box::new(std::iter::empty()),
            Bad::CutOff => Box::new(std::iter::once(&body[..body.len() / 2])),
            Bad::Slow => Box::new(body.chunks(body.len().div_ceil(8))),
            Bad::Huge | Bad::Endless => {
                let piece: &'static [u8] = &[b'x'; 1 << 20];
                Box::new(std::iter::repeat_n(piece, (HUGE >> 20) as usize))
            }
        };
        let mut taken = 0;
        for piece in pieces {
            if stream.write_all(piece).is_err() {
                break;
            }
            taken += piece.len() as u64;
            if matches!(bad, Bad::Slow) {
                thread::sleep(Duration::from_millis(250));
            }
        }
        taken
    }

    /// The list or the program comes from a server that misbehaves. `CASE` names one, because
    /// the highest memory is that of the whole process.
    #[test]
    #[ignore = "load test"]
    fn stress_bad_server() {
        use Bad::*;
        let case = std::env::var("CASE").expect("CASE");
        let (what, bad) = case.split_once('-').expect("list-... or program-...");
        let bad = *[Slow, CutOff, Huge, Endless, Refuses]
            .iter()
            .find(|b| format!("{b:?}").eq_ignore_ascii_case(bad))
            .expect("a kind");
        let in_list = what == "list";
        let program = vec![7u8; 12 << 20];
        let list = format!("0.2.0\n{}  {}\n", system::sha256(&program), asset("0.2.0"));
        let installed = Installed::new(b"old");
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let (tx, taken) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for mut stream in server.incoming().flatten() {
                let mut lines = BufReader::new(stream.try_clone().unwrap())
                    .lines()
                    .map_while(Result::ok);
                let is_list = lines.next().unwrap_or_default().contains("latest.txt");
                lines.find(|line| line.is_empty());
                let body = if is_list { list.as_bytes() } else { &program };
                if is_list == in_list {
                    let _ = tx.send(misbehave(&mut stream, bad, body));
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&[head.as_bytes(), body].concat());
                }
            }
        });
        let before = crate::stress::footprint().0;
        let start = Instant::now();
        let result = update(&url, &installed.exe, &installed.data, "0.1.0", &|_| {});
        let ms = start.elapsed().as_millis();
        let peak = crate::stress::footprint().1 - before;
        let taken = taken.recv_timeout(Duration::from_secs(5)).unwrap_or(0) >> 20;
        println!("{case}: {result:?}");
        println!(
            r#"PERF {{"item":"update, {case}","ms":{ms},"taken_mb":{taken},"extra_peak_mb":{peak:.0},"installed":{}}}"#,
            result.is_ok()
        );
        assert_eq!(result.is_ok(), matches!(bad, Slow));
        assert_eq!(
            installed.files(),
            if result.is_ok() { 2 } else { 1 },
            "a part of a download is left"
        );
        assert_eq!(kept(&installed.data).len(), usize::from(result.is_ok()));
    }
}
