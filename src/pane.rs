//! One tab: a file, the folder it is in, and the picture while the window shows it.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use slint::{ComponentHandle, Model, SharedString, VecModel};

use crate::anim;
use crate::decode::{DecodeError, Request, Target, is_svg};
use crate::folder::Folder;
use crate::render::{self, Pixels, Quality, Source};
use crate::viewport::{ImageRect, ScreenRect, Size, Viewport};
use crate::{MainWindow, PaneView, with_pane};

/// How long the view must sit still before the fast preview is redrawn smoothly.
const REFINE_DELAY: Duration = Duration::from_millis(150);
/// How long a window resize must settle before the image is decoded again at the new size.
const REDECODE_DELAY: Duration = Duration::from_millis(250);
/// How long the original stays once the view doesn't need it: zooming in again soon is sharp at once.
const RELEASE_DELAY: Duration = Duration::from_secs(5);
/// Slint reports one mouse-wheel notch as 60 logical pixels; each notch zooms by 1.1×.
const WHEEL_NOTCH: f64 = 60.0;

/// What the panes share.
pub struct Screen {
    pub ui: MainWindow,
    pub decoder: mpsc::Sender<Request>,
    pub renderer: mpsc::Sender<Redraw>,
    /// One row for every picture the window shows.
    pub rows: Rc<VecModel<PaneView>>,
    /// Gives every request and every view of any pane its own number.
    pub numbers: u64,
    /// Minimized, or covered by other windows: animations wait.
    pub hidden: bool,
    /// The folder listed last, while panes are being placed: often it is the same for all.
    pub listed: Option<Folder>,
}

impl Screen {
    pub fn scale(&self) -> f64 {
        self.ui.window().scale_factor() as f64
    }

    fn number(&mut self) -> u64 {
        self.numbers += 1;
        self.numbers
    }

    fn update(&self, slot: usize, change: impl FnOnce(&mut PaneView)) {
        if let Some(mut row) = self.rows.row_data(slot) {
            change(&mut row);
            self.rows.set_row_data(slot, row);
        }
    }
}

/// A settled view to draw smoothly on the render thread.
pub struct Redraw {
    pub slot: usize,
    view: u64,
    source: Source,
    region: ImageRect,
    screen: ScreenRect,
    then: Then,
}

/// What happens with a redraw if the pane still shows the same view.
pub type Then = fn(&mut Pane, Pixels, &mut Screen);

impl Redraw {
    pub fn draw(self) -> (u64, Pixels, Then) {
        let Redraw {
            view,
            source,
            region,
            screen,
            then,
            ..
        } = self;
        let pixels = match &source.vector {
            Some(vector) => render::rasterize(vector, region, screen.w, screen.h),
            None => render::render(&source, region, screen.w, screen.h, Quality::Smooth),
        };
        (view, pixels, then)
    }
}

struct Shown {
    /// The request that brought it.
    load: u64,
    source: Source,
    viewport: Viewport,
    full_requested: bool,
}

pub struct Pane {
    id: u64,
    path: PathBuf,
    /// Listed while the window shows this pane.
    folder: Option<Folder>,
    direction: isize,
    /// Changes on every navigation; what was decoded for an older one is dropped.
    load: u64,
    /// Changes whenever the pane shows something else; smooth redraws of older views are dropped.
    view: u64,
    /// Which row of the window it has. `None`: another tab is in front.
    slot: Option<usize>,
    area: ScreenRect,
    shown: Option<Shown>,
    /// What stands in place of the picture.
    message: SharedString,
    /// Zoom and position to go on with once the image is decoded again.
    parked: Option<Viewport>,
    /// Zoom when the current pinch began; the gesture reports scale relative to it.
    pinch_base: f64,
    refine: slint::Timer,
    redecode: slint::Timer,
    release: slint::Timer,
    animation: Option<mpsc::Receiver<anim::Frame>>,
    next_frame: slint::Timer,
}

impl Pane {
    pub fn new(path: PathBuf, screen: &mut Screen) -> Self {
        Self {
            id: screen.number(),
            path,
            folder: None,
            direction: 1,
            load: 0,
            view: 0,
            slot: None,
            area: ScreenRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            shown: None,
            message: SharedString::default(),
            parked: None,
            pinch_base: 1.0,
            refine: slint::Timer::default(),
            redecode: slint::Timer::default(),
            release: slint::Timer::default(),
            animation: None,
            next_frame: slint::Timer::default(),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_on_screen(&self) -> bool {
        self.slot.is_some()
    }

    pub fn waits_for(&self, load: u64) -> bool {
        self.load == load
    }

    pub fn shows(&self, view: u64) -> bool {
        self.view == view
    }

    /// Place in the folder and the number of images there.
    pub fn position(&self) -> Option<(usize, usize)> {
        self.folder
            .as_ref()
            .filter(|f| f.current().is_some())
            .map(Folder::position)
    }

    /// Where the user has zoomed and moved to in the image that is on screen now.
    pub fn viewport(&self) -> Option<&Viewport> {
        self.shown
            .as_ref()
            .filter(|shown| shown.load == self.load)
            .map(|shown| &shown.viewport)
    }

    #[cfg(test)]
    pub fn holds_picture(&self) -> bool {
        self.shown.is_some() || self.animation.is_some()
    }

    #[cfg(test)]
    pub fn holds_original(&self) -> bool {
        self.shown.as_ref().is_some_and(|shown| shown.source.is_full_resolution())
    }

    /// Puts the pane on screen, or moves it.
    pub fn place(&mut self, slot: usize, area: ScreenRect, screen: &mut Screen) {
        let was = self.slot.replace(slot);
        let moved = was != Some(slot) || self.area != area;
        self.area = area;
        if was.is_none() {
            self.open(screen);
        } else if moved {
            self.on_moved(screen);
        }
    }

    /// Another tab is in front: only the file and the view are kept. Pictures are large.
    pub fn put_away(&mut self) {
        if self.slot.take().is_none() {
            return;
        }
        if let Some(shown) = self.shown.take()
            && shown.load == self.load
        {
            self.parked = Some(shown.viewport);
        }
        (self.load, self.view) = (0, 0);
        self.message = SharedString::default();
        self.folder = None;
        self.animation = None;
        self.refine.stop();
        self.redecode.stop();
        self.release.stop();
        self.next_frame.stop();
    }

    /// Lists the folder and loads the file, also when both were loaded before.
    pub fn open(&mut self, screen: &mut Screen) {
        let listed = screen.listed.as_ref().and_then(|folder| folder.at(&self.path));
        match listed.map_or_else(|| Folder::open(&self.path), Ok) {
            Ok(folder) => {
                screen.listed = Some(folder.clone());
                self.folder = Some(folder);
                self.direction = 1;
                self.load_current(screen);
            }
            Err(e) => {
                self.folder = None;
                self.load = screen.number();
                self.show_message(format!("無法開啟 {}\n{e}", self.path.display()), screen);
            }
        }
    }

    pub fn navigate(&mut self, delta: isize, screen: &mut Screen) {
        if let Some(folder) = &mut self.folder
            && folder.step(delta)
        {
            self.direction = delta;
            self.parked = None;
            self.load_current(screen);
        }
    }

    /// Starts decoding the current file. The previous image stays up until the new one
    /// arrives, so flipping through a folder doesn't flash an empty window.
    fn load_current(&mut self, screen: &mut Screen) {
        self.load = screen.number();
        // Dropping the receiver ends the decoding thread.
        self.animation = None;
        self.next_frame.stop();
        let Some(folder) = &self.folder else { return };
        let Some(path) = folder.current() else {
            self.show_message(format!("找不到 {}", display_name(&self.path)), screen);
            return;
        };
        self.path = path.to_path_buf();
        self.request_first(screen);
    }

    fn request_first(&self, screen: &Screen) {
        // A view that was zoomed in needs the original anyway.
        let zoomed = self.parked.as_ref().is_some_and(|view| !view.is_fitted());
        let target = if zoomed && !is_svg(&self.path) {
            Target::Full
        } else {
            self.fitted(screen)
        };
        self.request(target, screen);
    }

    fn request(&self, target: Target, screen: &Screen) {
        let Some(slot) = self.slot else { return };
        let _ = screen.decoder.send(Request {
            slot,
            load: self.load,
            path: self.path.clone(),
            target,
        });
    }

    /// Returns whether a new image came on screen.
    pub fn on_decoded(&mut self, result: Result<Source, DecodeError>, screen: &mut Screen) -> bool {
        match result {
            Ok(source) => {
                let window = self.window();
                let mut new_image = false;
                match &mut self.shown {
                    // A re-decode of the image on screen: keep the user's zoom and position.
                    Some(shown) if shown.load == self.load => {
                        if shown.source.is_full_resolution() && !source.is_full_resolution() {
                            return false;
                        }
                        shown.source = source;
                    }
                    _ => {
                        new_image = true;
                        if anim::may_animate(&self.path) {
                            self.animation = Some(anim::play(self.path.clone()));
                            self.play_after(Duration::ZERO);
                        }
                        let viewport = match self.parked.take() {
                            Some(parked) => parked.reopened(source.full, window),
                            None => Viewport::fit(source.full, window),
                        };
                        self.shown = Some(Shown {
                            load: self.load,
                            source,
                            viewport,
                            full_requested: false,
                        });
                    }
                }
                if new_image || self.shows_whole_source() {
                    self.present(Quality::Fast, screen);
                }
                self.refine(screen);
                new_image
            }
            Err(DecodeError::NotFound) => {
                if let Some(folder) = &mut self.folder {
                    folder.remove_current(self.direction);
                }
                self.parked = None;
                self.load_current(screen);
                false
            }
            Err(DecodeError::Failed(reason)) => {
                let name = display_name(&self.path);
                self.show_message(format!("無法開啟 {name}\n{reason}"), screen);
                false
            }
        }
    }

    fn on_moved(&mut self, screen: &mut Screen) {
        let window = self.window();
        if let Some(shown) = &mut self.shown {
            shown.viewport.set_window(window);
            shown.full_requested = false;
        }
        if self.shown.is_some() {
            self.preview(screen);
        } else {
            self.show_text(screen);
        }
        self.after(&self.redecode, REDECODE_DELAY, Pane::redecode_if_needed);
    }

    fn after(&self, timer: &slint::Timer, delay: Duration, f: fn(&mut Pane, &mut Screen)) {
        let id = self.id;
        timer.start(slint::TimerMode::SingleShot, delay, move || {
            with_pane(id, f)
        });
    }

    fn play_after(&self, delay: Duration) {
        self.after(&self.next_frame, delay, Pane::show_next_frame);
    }

    pub fn show_next_frame(&mut self, screen: &mut Screen) {
        if screen.hidden {
            return;
        }
        let Some(frames) = &self.animation else {
            return;
        };
        match frames.try_recv() {
            Ok(frame) => {
                if let Some(shown) = &mut self.shown {
                    let full = Size {
                        w: frame.pixels.width() as f64,
                        h: frame.pixels.height() as f64,
                    };
                    shown.source = Source {
                        pixels: Pixels::Rgba(frame.pixels),
                        full,
                        vector: None,
                    };
                }
                self.present(Quality::Smooth, screen);
                self.play_after(frame.delay);
            }
            // The decoder is behind; check again shortly rather than block the UI.
            Err(TryRecvError::Empty) => self.play_after(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => self.animation = None,
        }
    }

    pub fn zoom_by(&mut self, wheel_delta: f32, x: f32, y: f32, screen: &mut Screen) {
        let factor = 1.1_f64.powf(wheel_delta as f64 / WHEEL_NOTCH);
        let anchor = to_physical(x, y, screen);
        self.change(screen, |v| v.zoom_to(v.zoom() * factor, anchor));
    }

    pub fn pan_by(&mut self, dx: f32, dy: f32, screen: &mut Screen) {
        let (dx, dy) = to_physical(dx, dy, screen);
        self.change(screen, |v| v.pan(dx, dy));
    }

    pub fn toggle_zoom(&mut self, x: f32, y: f32, screen: &mut Screen) {
        let anchor = to_physical(x, y, screen);
        self.change(screen, |v| v.toggle_actual_size(anchor));
    }

    pub fn pinch_started(&mut self) {
        if let Some(shown) = &self.shown {
            self.pinch_base = shown.viewport.zoom();
        }
    }

    pub fn pinch(&mut self, scale: f32, x: f32, y: f32, screen: &mut Screen) {
        let zoom = self.pinch_base * scale as f64;
        let anchor = to_physical(x, y, screen);
        self.change(screen, |v| v.zoom_to(zoom, anchor));
    }

    pub fn follow(&mut self, other: &Viewport, screen: &mut Screen) {
        self.change(screen, |v| v.follow(other));
    }

    /// Applies a zoom or pan and draws it fast. Once the view needs more detail than the
    /// fitted copy has, the full-resolution image is decoded in the background.
    fn change(&mut self, screen: &mut Screen, change: impl FnOnce(&mut Viewport)) {
        let Some(shown) = &mut self.shown else { return };
        change(&mut shown.viewport);
        if shown.load == self.load && shown.needs_original() && !shown.full_requested {
            shown.full_requested = true;
            self.request(Target::Full, screen);
        }
        self.preview(screen);
    }

    /// After a resize the fitted copy may be too small (blurry) or too large (wasted memory).
    fn redecode_if_needed(&mut self, screen: &mut Screen) {
        let load = self.load;
        let Some(shown) = self.shown.as_mut().filter(|shown| shown.load == load) else {
            // Moved before it was decoded for the first time.
            if self.position().is_some() {
                self.request_first(screen);
            }
            return;
        };
        if shown.needs_original() {
            shown.full_requested = true;
            self.request(Target::Full, screen);
            return;
        }
        if shown.source.is_full_resolution() || !shown.viewport.is_fitted() {
            return;
        }
        let Some((_, rect)) = shown.viewport.visible() else {
            return;
        };
        if (rect.w, rect.h) != (shown.source.pixels.width(), shown.source.pixels.height()) {
            self.request(self.fitted(screen), screen);
        }
    }

    /// Draws fast now, and smoothly once the view has been still for a moment.
    fn preview(&mut self, screen: &mut Screen) {
        self.present(Quality::Fast, screen);
        self.after(&self.refine, REFINE_DELAY, Pane::refine);
    }

    /// The decoded copy is exactly what the pane shows, so it needs no resampling.
    fn shows_whole_source(&self) -> bool {
        self.shown.as_ref().is_some_and(|shown| {
            let pixels = &shown.source.pixels;
            shown.viewport.is_fitted()
                && shown
                    .viewport
                    .visible()
                    .is_some_and(|(_, rect)| (rect.w, rect.h) == (pixels.width(), pixels.height()))
        })
    }

    /// Redraws the current view smoothly on the render thread: a complex SVG takes seconds.
    fn refine(&mut self, screen: &mut Screen) {
        if self.shows_whole_source() {
            return;
        }
        let (Some(shown), Some(slot)) = (&self.shown, self.slot) else {
            return;
        };
        let Some((region, rect)) = shown.viewport.visible() else {
            return;
        };
        let _ = screen.renderer.send(Redraw {
            slot,
            view: self.view,
            source: shown.source.clone(),
            region,
            screen: rect,
            then: Pane::on_redrawn,
        });
    }

    fn on_redrawn(&mut self, pixels: Pixels, screen: &mut Screen) {
        if let Some(slot) = self.slot {
            screen.update(slot, |row| row.frame = pixels.to_image());
        }
        self.after(&self.release, RELEASE_DELAY, Pane::release_original);
    }

    /// Makes a fitted copy of the original on the render thread, unless the view needs more.
    fn release_original(&mut self, screen: &mut Screen) {
        let (Some(shown), Some(slot)) = (&self.shown, self.slot) else {
            return;
        };
        let source = &shown.source;
        if source.vector.is_some() || self.animation.is_some() {
            return;
        }
        let Some((region, rect)) = Viewport::fit(source.full, self.window()).visible() else {
            return;
        };
        if rect.w >= source.pixels.width() || shown.needs_more_than(rect.w) {
            return;
        }
        let _ = screen.renderer.send(Redraw {
            slot,
            view: self.view,
            source: source.clone(),
            region,
            screen: rect,
            then: Pane::on_released,
        });
    }

    fn on_released(&mut self, copy: Pixels, _: &mut Screen) {
        if let Some(shown) = &mut self.shown {
            let original = std::mem::replace(&mut shown.source.pixels, copy);
            shown.full_requested = false;
            std::thread::spawn(move || drop(original));
        }
    }

    /// Draws the visible part of the image at window resolution.
    fn present(&mut self, quality: Quality, screen: &mut Screen) {
        self.view = screen.number();
        self.release.stop();
        self.message = SharedString::default();
        let (Some(shown), Some(slot)) = (&self.shown, self.slot) else {
            return;
        };
        let Some((region, rect)) = shown.viewport.visible() else {
            screen.update(slot, |row| row.frame = slint::Image::default());
            return;
        };
        let source = &shown.source;
        let pixels = if self.shows_whole_source() {
            source.pixels.clone()
        } else {
            render::render(source, region, rect.w, rect.h, quality)
        };
        let scale = screen.scale() as f32;
        screen.update(slot, |row| {
            row.message = Default::default();
            row.can_pan = shown.viewport.can_pan();
            row.frame = pixels.to_image();
            row.frame_x = rect.x as f32 / scale;
            row.frame_y = rect.y as f32 / scale;
            row.frame_width = rect.w as f32 / scale;
            row.frame_height = rect.h as f32 / scale;
        });
    }

    fn show_message(&mut self, text: String, screen: &mut Screen) {
        self.shown = None;
        self.view = screen.number();
        self.message = text.into();
        self.show_text(screen);
    }

    fn show_text(&self, screen: &Screen) {
        if let Some(slot) = self.slot {
            screen.update(slot, |row| {
                row.frame = Default::default();
                row.message = self.message.clone();
                row.can_pan = false;
            });
        }
    }

    fn fitted(&self, screen: &Screen) -> Target {
        Target::Fit {
            window: self.window(),
            scale: screen.scale(),
        }
    }

    fn window(&self) -> Size {
        Size {
            w: self.area.w as f64,
            h: self.area.h as f64,
        }
    }
}

impl Shown {
    fn needs_original(&self) -> bool {
        !self.source.is_full_resolution() && self.needs_more_than(self.source.pixels.width())
    }

    /// Whether a copy this wide lacks detail that the view shows.
    fn needs_more_than(&self, width: u32) -> bool {
        let detail = width as f64 / self.source.full.w;
        !self.viewport.is_fitted() && self.viewport.zoom() > detail * 1.001
    }
}

fn to_physical(x: f32, y: f32, screen: &Screen) -> (f64, f64) {
    let scale = screen.scale();
    (x as f64 * scale, y as f64 * scale)
}

pub fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Splits a file name so that its end stays readable when the start doesn't fit:
/// `IMG_20260101_123456.jpg` and `IMG_20260101_123457.jpg` would look the same otherwise.
pub fn split_name(name: &str) -> (&str, &str) {
    let dot = name
        .rfind('.')
        .filter(|&dot| dot > 0 && name.len() - dot <= 8);
    let stem = dot.unwrap_or(name.len());
    // Only between characters that stand on their own, never inside an emoji or an accent.
    let plain = |c: char| c.is_alphanumeric() || c.is_ascii_punctuation() || c == ' ';
    let start = name[..stem]
        .char_indices()
        .rev()
        .take(4)
        .take_while(|&(_, c)| plain(c))
        .last()
        .map_or(stem, |(i, _)| i);
    name.split_at(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_name_is_what_tells_photos_apart() {
        assert_eq!(
            split_name("IMG_20260101_123456.jpg"),
            ("IMG_20260101_12", "3456.jpg")
        );
        assert_eq!(split_name("a.png"), ("", "a.png"));
        assert_eq!(
            split_name("螢幕擷取畫面 2026.png"),
            ("螢幕擷取畫面 ", "2026.png")
        );
        assert_eq!(split_name("README"), ("RE", "ADME"));
        assert_eq!(split_name("a.not-an-extension"), ("a.not-an-exten", "sion"));
        assert_eq!(split_name(".jpg"), ("", ".jpg"));
        assert_eq!(split_name(""), ("", ""));
    }

    #[test]
    fn a_name_is_never_split_inside_a_character() {
        // A family emoji is five code points; é here is two.
        assert_eq!(split_name("trip 👨‍👩‍👧.jpg"), ("trip 👨‍👩‍👧", ".jpg"));
        assert_eq!(split_name("cafe\u{301}12.jpg"), ("cafe\u{301}", "12.jpg"));
    }
}
