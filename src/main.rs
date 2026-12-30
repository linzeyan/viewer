// Release builds on Windows shouldn't open a console window next to the viewer.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
mod alloc;
mod anim;
mod decode;
mod folder;
#[cfg(windows)]
mod instance;
#[cfg(target_os = "macos")]
mod open_files;
mod pane;
#[cfg(windows)]
mod register;
mod render;
mod settings;
#[cfg(test)]
mod stress;
mod tabs;
#[cfg(test)]
mod ui_tests;
mod update;
mod viewport;
mod worker;

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::rc::Rc;
use std::time::Duration;

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use decode::{DecodeError, Request};
use pane::{Pane, Redraw, Screen, Then};
use render::{Pixels, Source};
use settings::{Period, Settings};
use tabs::Tabs;
use viewport::ScreenRect;

slint::include_modules!();

#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOCATOR: alloc::Allocator = alloc::Allocator;

/// Starts a window of its own, whatever the settings say.
const NEW_WINDOW: &str = "--new-window";
/// Logical pixels between pictures side by side, and the width of the line around each.
const GAP: f64 = 4.0;
const LINE: f64 = 2.0;

struct App {
    screen: Screen,
    tabs: Tabs<Pane>,
    /// What the tab strip shows.
    strip: Rc<VecModel<TabView>>,
    /// Which pane every row of the window belongs to, and where it is.
    placed: Vec<(u64, ScreenRect)>,
    settings: Settings,
    settings_file: PathBuf,
    /// Where the version before the last update is kept.
    data: PathBuf,
    updates: update::Updates,
    /// Files asked for before the window had its real size and scale factor.
    pending: Vec<PathBuf>,
    window_ready: bool,
    /// There is another window, which this one shouldn't cover.
    second: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app(f: impl FnOnce(&mut App)) {
    APP.with_borrow_mut(|app| {
        if let Some(app) = app {
            f(app);
        }
    });
}

fn with_pane(id: u64, f: fn(&mut Pane, &mut Screen)) {
    with_app(|app| {
        if let Some(pane) = app.tabs.iter_mut().find(|pane| pane.id() == id) {
            f(pane, &mut app.screen);
        }
    });
}

impl App {
    fn new(ui: MainWindow, settings_file: PathBuf, data: PathBuf) -> Self {
        let decoder = worker::spawn(
            "decode",
            |r: &Request| r.slot,
            |request: Request| {
                let result = decode::decode(&request.path, request.target);
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.on_decoded(request.load, result));
                });
            },
        );
        let renderer = worker::spawn(
            "render",
            |r: &Redraw| r.slot,
            |redraw: Redraw| {
                let (view, pixels, then) = redraw.draw();
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.on_redrawn(view, pixels, then));
                });
            },
        );
        let rows = Rc::new(VecModel::default());
        let strip = Rc::new(VecModel::default());
        ui.set_panes(ModelRc::from(rows.clone()));
        ui.set_tabs(ModelRc::from(strip.clone()));
        let app = Self {
            screen: Screen {
                ui,
                decoder,
                renderer,
                rows,
                numbers: 0,
                hidden: false,
                listed: None,
            },
            tabs: Tabs::new(),
            strip,
            placed: Vec::new(),
            settings: Settings::load(&settings_file),
            settings_file,
            data,
            updates: update::Updates::default(),
            pending: Vec::new(),
            window_ready: false,
            second: false,
        };
        app.show_settings();
        app
    }

    /// Opens every file in a tab, or goes to the tab that already shows it.
    fn open(&mut self, paths: Vec<PathBuf>) {
        if !self.window_ready {
            self.pending.extend(paths);
            return;
        }
        for path in paths {
            let open = self.tabs.iter().position(|pane| pane.path() == path);
            match open {
                Some(index) => {
                    self.tabs.select(index);
                    if let Some(pane) = self.tabs.get_mut(index)
                        && pane.is_on_screen()
                    {
                        pane.open(&mut self.screen);
                    }
                }
                None => {
                    let pane = Pane::new(path, &mut self.screen);
                    self.tabs.push(pane);
                }
            }
        }
        self.layout();
    }

    #[cfg(target_os = "macos")]
    fn open_requested(&mut self, path: PathBuf) {
        self.open(vec![path]);
    }

    /// Until the native window exists Slint reports a placeholder size (10×15 at scale 1),
    /// so this is the earliest point a file can be decoded to fit.
    fn on_window_ready(&mut self) {
        self.fit_window_to_screen();
        self.window_ready = true;
        let pending = std::mem::take(&mut self.pending);
        self.open(pending);
        self.start_updates();
    }

    /// The default 1200×800 is larger than common screens at high scaling (1920×1080 at 150%
    /// is 1280×720 logical): shrink to 85% of the monitor and center there.
    fn fit_window_to_screen(&self) {
        let window = self.screen.ui.window();
        let Some(monitor) = window.with_winit_window(|w| w.current_monitor()).flatten() else {
            return;
        };
        let (screen, origin, size) = (monitor.size(), monitor.position(), window.size());
        let limit = |screen: u32| screen as f64 * 0.85;
        let shrink = (limit(screen.width) / size.width as f64)
            .min(limit(screen.height) / size.height as f64);
        if shrink >= 1.0 {
            return;
        }
        let new = slint::PhysicalSize::new(
            (size.width as f64 * shrink) as u32,
            (size.height as f64 * shrink) as u32,
        );
        window.set_size(new);
        let mut place = slint::PhysicalPosition::new(
            origin.x + (screen.width - new.width) as i32 / 2,
            origin.y + (screen.height - new.height) as i32 / 2,
        );
        if self.second {
            let given = window.position();
            place.x = given.x.min(origin.x + (screen.width - new.width) as i32);
            place.y = given.y.min(place.y);
        }
        window.set_position(place);
    }

    /// Where the pictures of the tabs on screen go, in whole physical pixels.
    fn areas(&self, count: usize) -> Vec<ScreenRect> {
        let scale = self.screen.scale();
        let size = self.screen.ui.window().size();
        let top = (Theme::get(&self.screen.ui).get_strip_height() as f64 * scale).round() as u32;
        let space = ScreenRect {
            x: 0,
            y: top as i32,
            w: size.width,
            h: size.height.saturating_sub(top),
        };
        let mut areas = tabs::areas(space, count, (GAP * scale).round() as u32);
        if count > 1 {
            let line = (LINE * scale).round() as u32;
            for area in &mut areas {
                area.x += line as i32;
                area.y += line as i32;
                area.w = area.w.saturating_sub(2 * line);
                area.h = area.h.saturating_sub(2 * line);
            }
        }
        areas
    }

    /// Brings the window in line with the tabs: which pictures are on screen, and where.
    fn layout(&mut self) {
        // What was listed for an earlier event may have changed since.
        self.screen.listed = None;
        // The size of a minimized window says nothing about the one it will have again.
        if !self.window_ready || self.screen.ui.window().is_minimized() {
            return;
        }
        let visible = self.tabs.visible();
        let areas = self.areas(visible.len());
        for (i, pane) in self.tabs.iter_mut().enumerate() {
            if !visible.contains(&i) {
                pane.put_away();
            }
        }
        let rows = self.screen.rows.clone();
        while rows.row_count() > areas.len() {
            rows.remove(rows.row_count() - 1);
        }
        let scale = self.screen.scale() as f32;
        let before = std::mem::take(&mut self.placed);
        for (slot, (index, area)) in visible.zip(areas).enumerate() {
            let Some(pane) = self.tabs.get_mut(index) else {
                continue;
            };
            let was = before.get(slot);
            let mut row = rows.row_data(slot).unwrap_or_default();
            if was.is_none_or(|(_, old)| *old != area) {
                // The old picture stays until the new one is there, unless it doesn't fit there.
                row.frame = slint::Image::default();
                row.x = area.x as f32 / scale;
                row.y = area.y as f32 / scale;
                row.width = area.w as f32 / scale;
                row.height = area.h as f32 / scale;
            }
            if was.is_none_or(|(id, _)| *id != pane.id()) {
                row.message = Default::default();
                row.can_pan = false;
            }
            if slot < rows.row_count() {
                rows.set_row_data(slot, row);
            } else {
                rows.push(row);
            }
            self.placed.push((pane.id(), area));
            pane.place(slot, area, &mut self.screen);
        }
        self.screen.listed = None;
        self.show_tabs();
    }

    /// The strip and the title of the window.
    fn show_tabs(&self) {
        let ui = &self.screen.ui;
        let (active, visible) = (self.tabs.active(), self.tabs.visible());
        let mut title = String::from("Viewer");
        for (i, pane) in self.tabs.iter().enumerate() {
            let name = pane::display_name(pane.path());
            let (head, tail) = pane::split_name(&name);
            let group = self.tabs.group(i);
            let mut counter = String::new();
            if i == active {
                title = name.clone();
                if let Some((index, total)) = pane.position() {
                    counter = format!("{index}/{total}");
                    title = format!("{name} — {index} / {total}");
                }
            }
            let tab = TabView {
                head: head.into(),
                tail: tail.into(),
                path: pane.path().display().to_string().into(),
                counter: counter.into(),
                active: i == active,
                on_screen: visible.contains(&i),
                joined_left: i > group.start,
                joined_right: i + 1 < group.end,
                can_leave: group.len() > 2,
                join_title: self.join_target(i).map_or("", |(_, title)| title).into(),
            };
            if i >= self.strip.row_count() {
                self.strip.push(tab);
            } else if self.strip.row_data(i).as_ref() != Some(&tab) {
                self.strip.set_row_data(i, tab);
            }
        }
        while self.strip.row_count() > self.tabs.len() {
            self.strip.remove(self.strip.row_count() - 1);
        }
        ui.set_active_tab(active as i32);
        ui.set_focused_pane((active - visible.start) as i32);
        ui.set_window_title(title.into());
    }

    /// Which tab comes on screen when "side by side" is chosen on the tab at `index`, and what
    /// that is called. On a tab that is on screen already it is the nearest one that isn't.
    fn join_target(&self, index: usize) -> Option<(usize, &'static str)> {
        let visible = self.tabs.visible();
        let (target, title) = if !visible.contains(&index) {
            (index, "和目前的圖並排")
        } else if visible.end < self.tabs.len() {
            (visible.end, "和右邊的分頁並排")
        } else {
            (visible.start.checked_sub(1)?, "和左邊的分頁並排")
        };
        self.tabs.can_join(target).then_some((target, title))
    }

    fn select(&mut self, index: usize) {
        self.tabs.select(index);
        self.layout();
    }

    fn step(&mut self, delta: isize) {
        self.tabs.step(delta);
        self.layout();
    }

    /// The window goes with its last tab.
    fn close(&mut self, index: usize) {
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.close_window();
        } else {
            self.layout();
        }
    }

    fn close_window(&self) {
        let _ = self.screen.ui.hide();
    }

    fn join(&mut self, index: usize) {
        if let Some((target, _)) = self.join_target(index) {
            self.tabs.join(target);
            self.layout();
        }
    }

    fn leave(&mut self, index: usize) {
        self.tabs.leave(index);
        self.layout();
    }

    fn separate(&mut self, index: usize) {
        self.tabs.separate(index);
        self.layout();
    }

    /// Moves a tab to a window of its own.
    fn detach(&mut self, index: usize) {
        let Some(pane) = self.tabs.get(index) else {
            return;
        };
        match new_window([pane.path()]) {
            Ok(_) => self.close(index),
            Err(e) => self.show_error(&format!("無法開新視窗：{e}")),
        }
    }

    fn navigate(&mut self, delta: isize) {
        let active = self.tabs.active();
        if let Some(pane) = self.tabs.get_mut(active) {
            pane.navigate(delta, &mut self.screen);
            self.show_tabs();
        }
    }

    fn press_pane(&mut self, slot: usize) {
        self.tabs.select(self.tabs.visible().start + slot);
        self.show_tabs();
    }

    /// Zooms or moves a picture, and those next to it if they are linked.
    fn change_view(&mut self, slot: usize, change: impl FnOnce(&mut Pane, &mut Screen)) {
        let index = self.tabs.visible().start + slot;
        if let Some(pane) = self.tabs.get_mut(index) {
            change(pane, &mut self.screen);
            if self.settings.linked {
                self.link_to(index);
            }
        }
    }

    fn link_to(&mut self, leader: usize) {
        let Some(view) = self.tabs.get(leader).and_then(Pane::viewport).cloned() else {
            return;
        };
        for i in self.tabs.visible().filter(|&i| i != leader) {
            if let Some(pane) = self.tabs.get_mut(i) {
                pane.follow(&view, &mut self.screen);
            }
        }
    }

    fn toggle_linked(&mut self) {
        let linked = !self.settings.linked;
        self.change_settings(|s| s.linked = linked);
        if linked {
            self.link_to(self.tabs.active());
        }
    }

    fn on_decoded(&mut self, load: u64, result: Result<Source, DecodeError>) {
        let Some(index) = self.tabs.iter().position(|pane| pane.waits_for(load)) else {
            return;
        };
        let Some(pane) = self.tabs.get_mut(index) else {
            return;
        };
        let new_image = pane.on_decoded(result, &mut self.screen);
        if new_image && self.settings.linked {
            self.catch_up(index);
        }
        self.show_tabs();
    }

    /// A picture that comes next to others that are zoomed in shows the same part.
    fn catch_up(&mut self, index: usize) {
        let others = self.tabs.visible().filter(|&i| i != index);
        let view = others
            .filter_map(|i| self.tabs.get(i).and_then(Pane::viewport))
            .find(|view| !view.is_fitted())
            .cloned();
        if let (Some(view), Some(pane)) = (view, self.tabs.get_mut(index)) {
            pane.follow(&view, &mut self.screen);
        }
    }

    fn on_redrawn(&mut self, view: u64, pixels: Pixels, then: Then) {
        if let Some(pane) = self.tabs.iter_mut().find(|pane| pane.shows(view)) {
            then(pane, pixels, &mut self.screen);
        }
    }

    fn set_hidden(&mut self, hidden: bool) {
        if std::mem::replace(&mut self.screen.hidden, hidden) && !hidden {
            // The window may have lost what it showed, and Slint draws only what changes.
            let ui = &self.screen.ui;
            ui.set_repaint(ui.get_repaint().wrapping_add(1));
            self.layout();
            for pane in self.tabs.iter_mut().filter(|pane| pane.is_on_screen()) {
                pane.show_next_frame(&mut self.screen);
            }
        }
    }

    fn on_window_resized(&mut self) {
        self.set_hidden(self.screen.ui.window().is_minimized());
    }

    /// Changes the settings here and in the file.
    fn change_settings(&mut self, change: impl Fn(&mut Settings)) {
        let saved = self.try_settings(change);
        self.show_unsaved(saved);
    }

    fn try_settings(&mut self, change: impl Fn(&mut Settings)) -> std::io::Result<()> {
        let saved = self.settings.change(&self.settings_file, &change);
        self.show_settings();
        saved
    }

    fn show_unsaved(&self, saved: std::io::Result<()>) {
        if let Err(e) = saved {
            self.show_error(&format!("設定無法儲存，只在這個視窗有效：{e}"));
        }
    }

    fn show_settings(&self) {
        let (ui, settings) = (&self.screen.ui, &self.settings);
        ui.set_settings_error(Default::default());
        ui.set_frameless(cfg!(any(windows, test)) && !settings.title_bar);
        ui.set_title_bar_setting(settings.title_bar);
        ui.set_tabs_setting(settings.tabs);
        ui.set_check_setting(settings.check);
        ui.set_install_setting(settings.install);
        ui.set_linked(settings.linked);
        let period = Period::ALL.iter().position(|p| *p == settings.period);
        ui.set_period_setting(period.unwrap_or_default() as i32);
        self.show_updates();
    }

    fn show_error(&self, text: &str) {
        self.screen.ui.set_settings_error(text.into());
        self.screen.ui.set_settings_open(true);
        self.show_updates();
    }

    fn set(&mut self, what: Setting, on: bool) {
        self.change_settings(|s| match what {
            Setting::Tabs => s.tabs = on,
            Setting::TitleBar => s.title_bar = on,
            Setting::Check => s.check = on,
            Setting::Install => s.install = on,
        });
        if on && matches!(what, Setting::Check | Setting::Install) {
            self.check_if_due();
        }
    }

    fn set_period(&mut self, index: usize) {
        if let Some(period) = Period::ALL.get(index) {
            self.change_settings(|s| s.period = *period);
            self.check_if_due();
        }
    }
}

fn new_window(paths: impl IntoIterator<Item = impl AsRef<OsStr>>) -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg(NEW_WINDOW)
        .args(paths)
        .spawn()
}

/// What the user does in the window.
fn connect(ui: &MainWindow) {
    ui.on_resized(|| with_app(App::layout));
    ui.on_navigate(|delta| with_app(|app| app.navigate(delta as isize)));
    ui.on_press_pane(|slot| with_app(|app| app.press_pane(slot as usize)));
    ui.on_zoom_by(|slot, delta, x, y| {
        with_app(|app| app.change_view(slot as usize, |pane, s| pane.zoom_by(delta, x, y, s)));
    });
    ui.on_pan_by(|slot, dx, dy| {
        with_app(|app| app.change_view(slot as usize, |pane, s| pane.pan_by(dx, dy, s)));
    });
    ui.on_toggle_zoom(|slot, x, y| {
        with_app(|app| app.change_view(slot as usize, |pane, s| pane.toggle_zoom(x, y, s)));
    });
    ui.on_pinch_started(|slot| {
        with_app(|app| app.change_view(slot as usize, |pane, _| pane.pinch_started()));
    });
    ui.on_pinch(|slot, scale, x, y| {
        with_app(|app| app.change_view(slot as usize, |pane, s| pane.pinch(scale, x, y, s)));
    });
    ui.on_toggle_linked(|| with_app(App::toggle_linked));

    ui.on_select_tab(|i| with_app(|app| app.select(i as usize)));
    ui.on_step_tab(|delta| with_app(|app| app.step(delta as isize)));
    ui.on_close_tab(|i| with_app(|app| app.close(i as usize)));
    ui.on_join_tab(|i| with_app(|app| app.join(i as usize)));
    ui.on_leave_tab(|i| with_app(|app| app.leave(i as usize)));
    ui.on_separate_tab(|i| with_app(|app| app.separate(i as usize)));
    ui.on_detach_tab(|i| with_app(|app| app.detach(i as usize)));
    ui.on_close_window(|| with_app(|app| app.close_window()));

    ui.on_settings_opened(|| with_app(|app| app.show_settings()));
    ui.on_set(|what, on| with_app(|app| app.set(what, on)));
    ui.on_set_period(|i| with_app(|app| app.set_period(i as usize)));
    ui.on_check_now(|| with_app(|app| app.check_now()));
    ui.on_update_now(|| with_app(|app| app.update_now()));
    ui.on_skip_update(|| with_app(|app| app.skip_update()));
    ui.on_restart(|| with_app(|app| app.restart()));
    ui.on_go_back(|| with_app(|app| app.go_back()));
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    if let Some(code) = register::run_cli() {
        std::process::exit(code);
    }

    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let new_window = args.first().is_some_and(|arg| arg == NEW_WINDOW);
    if new_window {
        args.remove(0);
    }
    // Another process has another current folder.
    let paths: Vec<PathBuf> = args
        .into_iter()
        .map(|arg| std::path::absolute(&arg).unwrap_or_else(|_| arg.into()))
        .collect();
    let settings_file = settings::file();
    #[cfg(windows)]
    let second = {
        let first = instance::start();
        if !first
            && !new_window
            && Settings::load(&settings_file).tabs
            && instance::hand_over(&paths)
        {
            return Ok(());
        }
        !first
    };
    #[cfg(not(windows))]
    let second = new_window;

    // Pinned in code so an inherited SLINT_BACKEND can't switch to a GPU renderer.
    let backend = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into());
    #[cfg(windows)]
    let backend = backend.with_winit_window_attributes_hook(|attributes| {
        use slint::winit_030::winit::platform::windows::{
            CornerPreference, WindowAttributesExtWindows,
        };
        // What a window with a title bar gets from Windows by itself.
        attributes
            .with_undecorated_shadow(true)
            .with_corner_preference(CornerPreference::Round)
    });
    backend.select()?;

    #[cfg(windows)]
    dark_menus();
    let ui = MainWindow::new()?;
    connect(&ui);
    #[cfg(windows)]
    Theme::get(&ui).set_icon_font(icon_font().into());
    let mut app = App::new(ui.clone_strong(), settings_file, settings::data());
    app.pending = paths;
    app.second = second;
    APP.set(Some(app));

    #[cfg(target_os = "macos")]
    open_files::install(|path| with_app(|app| app.open_requested(path)));

    let weak = ui.as_weak();
    slint::spawn_local(async move {
        let Some(ui) = weak.upgrade() else { return };
        if ui.window().winit_window().await.is_ok() {
            with_app(App::on_window_ready);
        }
    })
    .expect("event loop exists");
    // Moving the window to a display with another scale factor keeps its logical size,
    // so `changed width` doesn't fire, yet the image must be redrawn at the new density.
    ui.window().on_winit_window_event(|_, event| {
        // Slint applies the change after this filter returns.
        let later = |f: fn(&mut App)| {
            slint::Timer::single_shot(Duration::ZERO, move || with_app(f));
        };
        match event {
            WindowEvent::ScaleFactorChanged { .. } => later(App::layout),
            WindowEvent::Occluded(true) => later(|app| app.set_hidden(true)),
            WindowEvent::Occluded(false) => later(|app| app.set_hidden(false)),
            // Windows reports minimizing as a change of size, never as `Occluded`.
            WindowEvent::Resized(_) if cfg!(windows) => later(App::on_window_resized),
            _ => {}
        }
        EventResult::Propagate
    });

    ui.run()?;
    APP.set(None);
    update::finish();
    Ok(())
}

/// Context menus as dark as the window, whatever the colours of the system are.
#[cfg(windows)]
fn dark_menus() {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    // Windows has no documented function for this; Explorer uses the same one.
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FORCE_DARK: i32 = 2;
    const FIRST_BUILD: u32 = 17763;
    let build = windows_registry::LOCAL_MACHINE
        .open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .and_then(|key| key.get_string("CurrentBuildNumber"));
    if !build.is_ok_and(|build| build.parse().is_ok_and(|build: u32| build >= FIRST_BUILD)) {
        return;
    }
    // SAFETY: since that build this number is a function that takes and returns an int.
    unsafe {
        let library = windows_sys::core::w!("uxtheme.dll");
        let library = LoadLibraryExW(library, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return;
        }
        if let Some(function) = GetProcAddress(library, SET_PREFERRED_APP_MODE as *const u8) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(function);
            set(FORCE_DARK);
        }
    }
}

/// Windows 11 has a newer set of the same icons.
#[cfg(windows)]
fn icon_font() -> &'static str {
    let fonts = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default()).join("Fonts");
    if fonts.join("SegoeIcons.ttf").exists() {
        "Segoe Fluent Icons"
    } else {
        "Segoe MDL2 Assets"
    }
}
