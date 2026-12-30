//! Drives the whole app with mouse and keyboard, in a window that only exists in memory.
//! With `VIEWER_SHOTS=<folder>` every step is also written there as a picture.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{
    EventLoopProxy, Key, Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize, Rgb8Pixel, SharedPixelBuffer};

use super::*;

#[path = "stress_app.rs"]
mod stress_app;

type Queue = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

struct Memory {
    window: Rc<MinimalSoftwareWindow>,
    queue: Queue,
    start: Instant,
    skipped: Rc<Cell<Duration>>,
}

struct Proxy(Queue);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), slint::EventLoopError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

impl Platform for Memory {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.queue.clone())))
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed() + self.skipped.get()
    }
}

const SIZE: PhysicalSize = PhysicalSize {
    width: 1500,
    height: 1000,
};
const SCALE: f32 = 1.25;

struct Driver {
    window: Rc<MinimalSoftwareWindow>,
    ui: MainWindow,
    queue: Queue,
    skipped: Rc<Cell<Duration>>,
    shots: Option<PathBuf>,
    count: usize,
    dir: tempfile::TempDir,
}

impl Driver {
    fn new() -> Self {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let queue = Queue::default();
        let skipped = Rc::default();
        let platform = Memory {
            window: window.clone(),
            queue: queue.clone(),
            start: Instant::now(),
            skipped: Rc::clone(&skipped),
        };
        slint::platform::set_platform(Box::new(platform)).unwrap();
        let ui = MainWindow::new().unwrap();
        connect(&ui);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config/settings.txt");
        APP.set(Some(App::new(
            ui.clone_strong(),
            file,
            dir.path().join("data"),
        )));
        ui.show().unwrap();
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: SCALE,
        });
        window.set_size(SIZE);
        let shots = std::env::var_os("VIEWER_SHOTS").map(PathBuf::from);
        let mut driver = Self {
            window,
            ui,
            queue,
            skipped,
            shots,
            count: 0,
            dir,
        };
        driver.settle();
        with_app(App::on_window_ready);
        driver.settle();
        driver
    }

    fn turn(&self) {
        for event in std::mem::take(&mut *self.queue.lock().unwrap()) {
            event();
        }
        slint::platform::update_timers_and_animations();
    }

    /// Until everything has been decoded, drawn and drawn again smoothly.
    fn settle(&mut self) {
        let start = Instant::now();
        let mut quiet_since = start;
        loop {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "it never gets quiet"
            );
            // In this order: a job hands over its result before it ends.
            let mut busy = worker::RUNNING.load(SeqCst) > 0;
            busy |= !self.queue.lock().unwrap().is_empty();
            // Drawing smoothly and decoding again wait for a timer.
            busy |= slint::platform::duration_until_next_timer_update()
                .is_some_and(|wait| wait < Duration::from_millis(300));
            self.turn();
            with_app(|app| {
                let panes = app.tabs.iter().filter(|pane| pane.is_on_screen());
                let rows = app.screen.rows.iter();
                busy |= panes
                    .zip(rows)
                    .any(|(p, row)| p.viewport().is_none() && row.message.is_empty());
            });
            if busy {
                quiet_since = Instant::now();
            } else if quiet_since.elapsed() > Duration::from_millis(40) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Moves the clock on, as if nobody touched the window for so long.
    fn wait(&mut self, seconds: f32) {
        let time = Duration::from_secs_f32(seconds);
        self.skipped.set(self.skipped.get() + time);
        self.settle();
    }

    fn pixels(&self) -> SharedPixelBuffer<Rgb8Pixel> {
        let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(SIZE.width, SIZE.height);
        self.window.request_redraw();
        self.window.draw_if_needed(|renderer| {
            renderer.render(buffer.make_mut_slice(), SIZE.width as usize);
        });
        buffer
    }

    fn look(&self) -> Vec<Rgb8Pixel> {
        self.pixels().as_slice().to_vec()
    }

    fn shot(&mut self, name: &str) -> SharedPixelBuffer<Rgb8Pixel> {
        self.settle();
        let pixels = self.pixels();
        if let Some(folder) = &self.shots {
            self.count += 1;
            let file = folder.join(format!("{:02}-{name}.png", self.count));
            let (w, h) = (pixels.width(), pixels.height());
            image::save_buffer(file, pixels.as_bytes(), w, h, image::ColorType::Rgb8).unwrap();
        }
        pixels
    }

    fn click(&mut self, x: f32, y: f32, button: PointerEventButton) {
        let position = LogicalPosition::new(x, y);
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            self.window.dispatch_event(event);
        }
        self.settle();
    }

    fn wheel(&mut self, x: f32, y: f32, notches: f32) {
        let position = LogicalPosition::new(x, y);
        self.window
            .dispatch_event(WindowEvent::PointerMoved { position });
        let (delta_x, delta_y) = (0.0, 60.0 * notches);
        self.window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x,
            delta_y,
        });
        self.settle();
    }

    fn keys(&mut self, modifiers: &[Key], text: impl Into<slint::SharedString>) {
        let text = text.into();
        for key in modifiers {
            self.window.dispatch_event(WindowEvent::KeyPressed {
                text: (*key).into(),
            });
        }
        self.window
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.window
            .dispatch_event(WindowEvent::KeyReleased { text });
        for key in modifiers {
            self.window.dispatch_event(WindowEvent::KeyReleased {
                text: (*key).into(),
            });
        }
        self.settle();
    }

    fn open(&mut self, files: &[&Path]) {
        let files = files.iter().map(PathBuf::from).collect();
        with_app(|app| app.open(files));
        self.settle();
    }

    /// The tabs as `name counter`, `*` for the active one, `+` when joined to the one before.
    fn tabs(&self) -> Vec<String> {
        let tabs = self.ui.get_tabs();
        tabs.iter()
            .map(|t| {
                let (joined, active) = (
                    if t.joined_left { "+" } else { "" },
                    if t.active { "*" } else { "" },
                );
                format!("{joined}{}{}{active} {}", t.head, t.tail, t.counter)
                    .trim_end()
                    .into()
            })
            .collect()
    }

    /// The middle of a tab, for a click.
    fn tab(&self, index: usize) -> (f32, f32) {
        let space = SIZE.width as f32 / SCALE - 36.0 - 3.0 * 46.0 - 48.0;
        let width = (space / self.ui.get_tabs().row_count() as f32).clamp(148.0, 232.0);
        (2.0 + width * (index as f32 + 0.4), 18.0)
    }

    fn pane(&self, index: usize) -> PaneView {
        self.ui.get_panes().row_data(index).unwrap()
    }

    /// The colour in the middle of a pane, as drawn.
    fn color(&self, index: usize) -> [u8; 3] {
        let pane = self.pane(index);
        let at = |from: f32, length: f32| ((from + length / 2.0) * SCALE) as u32;
        let (x, y) = (at(pane.x, pane.width), at(pane.y, pane.height));
        let pixel = self.pixels().as_slice()[(y * SIZE.width + x) as usize];
        [pixel.r, pixel.g, pixel.b]
    }

    /// Whether the tab in front is what the strip shows there.
    fn active_at(&self, x: f32) -> bool {
        let at = |length: f32| (length * SCALE) as u32;
        let pixel = self.pixels().as_slice()[(at(30.0) * SIZE.width + at(x)) as usize];
        [pixel.r, pixel.g, pixel.b] == [0x33; 3]
    }

    fn image(&self, name: &str, w: u32, h: u32, color: [u8; 3]) -> PathBuf {
        let file = self.dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        image::RgbImage::from_fn(w, h, |x, y| {
            // Lines, so that zooming shows, but not where the tests look.
            let line = (x % 200 == 40 || y % 200 == 40) && x.abs_diff(w / 2) > 30;
            image::Rgb(if line { [255; 3] } else { color })
        })
        .save(&file)
        .unwrap();
        file
    }
}

/// 「A GIF takes 84 % of a core while the window is minimized」: without a title bar Windows gives
/// a minimized window a small size, not an empty one, and the pictures were fitted to that too.
fn fb20261229a_a_minimized_window_does_nothing(d: &mut Driver) {
    let file = d.dir.path().join("moving/a.gif");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut gif = image::codecs::gif::GifEncoder::new(std::fs::File::create(&file).unwrap());
    for color in [RED, GREEN, BLUE, GOLD] {
        let [r, g, b] = color;
        let picture = image::RgbaImage::from_pixel(300, 200, image::Rgba([r, g, b, 255]));
        let delay = image::Delay::from_numer_denom_ms(400, 1);
        gif.encode_frame(image::Frame::from_parts(picture, 0, 0, delay))
            .unwrap();
    }
    drop(gif);
    d.open(&[&file]);

    // How often something is drawn or decoded in a second.
    let work = |d: &Driver| {
        let numbers = || {
            let mut numbers = 0;
            with_app(|app| numbers = app.screen.numbers);
            numbers
        };
        let (before, start) = (numbers(), Instant::now());
        while start.elapsed() < Duration::from_secs(1) {
            d.turn();
            std::thread::sleep(Duration::from_millis(5));
        }
        numbers() - before
    };
    let resize = |d: &Driver, minimized: bool, size: PhysicalSize| {
        d.window.window().set_minimized(minimized);
        d.window.set_size(size);
        with_app(App::on_window_resized);
    };
    assert!(work(d) >= 2, "it plays");
    resize(d, true, PhysicalSize::new(280, 49));
    assert_eq!(work(d), 0, "minimized");
    let red = d.image("moving/b.png", 300, 200, RED);
    with_app(|app| app.open(vec![red.clone()]));
    resize(d, false, SIZE);
    d.settle();
    assert_eq!(d.color(0), RED, "opened while it was minimized");
    d.keys(&[Key::Control], "w");
    assert!(work(d) >= 2, "it plays again");
    d.keys(&[Key::Control], "w");
}

/// How many panes have their picture in full.
fn originals() -> usize {
    let mut count = 0;
    with_app(|app| count = app.tabs.iter().filter(|pane| pane.holds_original()).count());
    count
}

/// Longer than a pane keeps an original that it doesn't need.
const LONG: f32 = 6.0;

/// What the render thread is asked for in the next seconds, instead of having it done.
fn asked(d: &mut Driver, seconds: f32) -> Vec<Redraw> {
    let (mut renderer, asked) = mpsc::channel();
    with_app(|app| std::mem::swap(&mut app.screen.renderer, &mut renderer));
    d.wait(seconds);
    with_app(|app| std::mem::swap(&mut app.screen.renderer, &mut renderer));
    drop(renderer);
    asked.iter().collect()
}

/// Zooms the first pane by notches of the wheel, and doesn't wait for anything.
fn zoom_now(notches: f32) {
    with_app(|app| {
        app.change_view(0, |pane, s| {
            pane.zoom_by(60.0 * notches, 300.0, 300.0, s)
        })
    });
}

/// Four photos of 48 MP side by side took 650 MB for as long as they were open, once they had been
/// zoomed in.
fn an_original_goes_after_zooming_out(d: &mut Driver) {
    let photo = d.image("large/a.png", 3000, 2000, RED);
    d.open(&[&photo]);
    d.wheel(300.0, 300.0, 8.0);
    let zoomed = d.look();
    d.wait(LONG);
    assert_eq!(originals(), 1, "it is needed");

    d.wheel(300.0, 300.0, -9.0);
    let fitted = d.look();
    d.wait(3.0);
    zoom_now(8.0);
    assert_eq!(originals(), 1, "zooming in again is sharp at once");
    d.settle();
    d.wait(3.0);
    zoom_now(-9.0);
    let mut redraws = asked(d, 2.5);
    assert_eq!(redraws.len(), 1, "only the view: the time starts anew");
    with_app(|app| app.screen.renderer.send(redraws.remove(0)).unwrap());
    d.settle();

    d.pixels();
    d.wait(LONG);
    assert_eq!(originals(), 0, "it is kept");
    let drawn = d.window.draw_if_needed(|_| ());
    assert!(!drawn && d.look() == fitted, "it shows when the original goes");
    zoom_now(0.0);
    d.settle();
    assert!(d.look() == fitted, "it shows at the next change");
    assert!(asked(d, LONG).is_empty(), "once is enough");
    d.wheel(300.0, 300.0, 8.0);
    assert!(originals() == 1 && d.look() == zoomed, "it comes back");

    // It may also come when the view is whole again already.
    d.wheel(300.0, 300.0, -9.0);
    d.wait(LONG);
    zoom_now(8.0);
    zoom_now(-9.0);
    d.settle();
    assert_eq!(originals(), 1);
    d.wait(LONG);
    assert_eq!(originals(), 0);

    // In a window that is minimized, and of a file that is gone.
    d.wheel(300.0, 300.0, 8.0);
    d.wheel(300.0, 300.0, -9.0);
    let minimize = |d: &Driver, minimized: bool| {
        d.window.window().set_minimized(minimized);
        with_app(App::on_window_resized);
    };
    minimize(d, true);
    std::fs::remove_file(&photo).unwrap();
    d.wait(LONG);
    assert_eq!(originals(), 0);
    minimize(d, false);
    d.settle();
    assert!(d.look() == fitted, "after it was minimized");
    d.keys(&[Key::Control], "w");
}

/// The user goes on before the copy that stands in for the original is there.
fn a_late_copy_is_dropped(d: &mut Driver) {
    let red = d.image("late/a.png", 3000, 2000, RED);
    let green = d.image("late/b.png", 3000, 2000, GREEN);
    d.open(&[&red, &green]);
    d.keys(&[Key::Control], "1");
    let late = |d: &mut Driver| {
        d.wheel(300.0, 300.0, 8.0);
        d.wheel(300.0, 300.0, -30.0);
        let mut asked = asked(d, LONG);
        assert_eq!(asked.len(), 1);
        asked.remove(0)
    };
    let arrives = |d: &mut Driver, copy: Redraw| {
        let before = d.look();
        let (view, pixels, then) = copy.draw();
        with_app(|app| app.on_redrawn(view, pixels, then));
        d.settle();
        assert!(d.look() == before);
    };
    let copy = late(d);
    d.wheel(300.0, 300.0, 8.0);
    arrives(d, copy);
    assert_eq!(originals(), 1, "zoomed in again");
    let copy = late(d);
    d.keys(&[], Key::RightArrow);
    d.wheel(300.0, 300.0, 8.0);
    arrives(d, copy);
    assert_eq!(originals(), 1, "at the next picture");
    let copy = late(d);
    d.keys(&[Key::Control], "2");
    d.wheel(300.0, 300.0, 8.0);
    arrives(d, copy);
    assert_eq!(originals(), 1, "in another tab");

    // Side by side both go.
    with_app(|app| app.join(0));
    d.wheel(200.0, 400.0, 10.0);
    d.wheel(200.0, 400.0, -30.0);
    assert_eq!(originals(), 2);
    let both = d.look();
    d.wait(LONG);
    assert!(originals() == 0 && d.look() == both);
    d.keys(&[Key::Control], "w");
    d.keys(&[Key::Control], "w");
}

/// Hardly larger than fitted, and smaller than fitted since the window grew.
fn an_original_goes_from_views_that_are_not_fitted(d: &mut Driver) {
    let photo = d.image("nearly/a.png", 3000, 2000, RED);
    d.open(&[&photo]);
    let zoom = || {
        let mut zoom = 0.0;
        with_app(|app| zoom = app.tabs.get(0).unwrap().viewport().unwrap().zoom());
        zoom
    };
    let zoom_to = |d: &mut Driver, to: f64| {
        with_app(|app| {
            app.change_view(0, |pane, s| {
                pane.pinch_started();
                pane.pinch((to / pane.viewport().unwrap().zoom()) as f32, 600.0, 400.0, s);
            })
        });
        d.settle();
    };
    let fit = zoom();
    let smaller = PhysicalSize::new(1200, 800);
    for (window, to) in [(SIZE, fit * 1.0002), (smaller, fit * 0.95)] {
        d.window.set_size(window);
        d.settle();
        zoom_to(d, 1.0);
        zoom_to(d, to);
        d.window.set_size(SIZE);
        d.settle();
        assert!(originals() == 1 && zoom() != fit);
        let before = d.look();
        d.wait(LONG);
        assert!(originals() == 0 && d.look() == before, "at {to}");
        zoom_to(d, to);
        assert!(asked(d, LONG).is_empty() && originals() == 0, "at {to}");
        zoom_to(d, 0.01);
    }
    d.keys(&[Key::Control], "w");
}

/// Of these the original is what a fitted view shows, or more than a decoded picture.
fn some_originals_stay(d: &mut Driver) {
    let small = d.image("small/a.png", 400, 300, BLUE);
    let vector = small.with_file_name("a.svg");
    std::fs::write(
        &vector,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="3000"><circle r="2000"/></svg>"#,
    )
    .unwrap();
    // Every frame is on screen for longer than an original is kept.
    let slow = small.with_file_name("a.gif");
    let file = std::fs::File::create(&slow).unwrap();
    let mut gif = image::codecs::gif::GifEncoder::new_with_speed(file, 30);
    for green in [90, 180] {
        let picture = image::RgbaImage::from_pixel(1600, 1200, image::Rgba([0, green, 0, 255]));
        let delay = image::Delay::from_numer_denom_ms(60_000, 1);
        gif.encode_frame(image::Frame::from_parts(picture, 0, 0, delay))
            .unwrap();
    }
    drop(gif);
    for file in [&small, &vector, &slow] {
        d.open(&[file]);
        d.window.set_size(PhysicalSize::new(1200, 800));
        d.settle();
        assert_eq!(originals(), 1);
        d.wheel(300.0, 300.0, 8.0);
        d.wheel(300.0, 300.0, -9.0);
        assert!(asked(d, LONG).is_empty(), "{}", file.display());
        // Not fitted, and no more than the fitted view shows.
        zoom_now(0.002);
        d.settle();
        assert!(asked(d, LONG).is_empty(), "{}", file.display());
        d.keys(&[Key::Control], "w");
        d.window.set_size(SIZE);
    }
}

const RED: [u8; 3] = [200, 40, 40];
const GREEN: [u8; 3] = [40, 160, 60];
const BLUE: [u8; 3] = [40, 70, 200];
const GOLD: [u8; 3] = [210, 160, 30];

#[test]
fn a_window_with_tabs() {
    let mut d = Driver::new();
    d.shot("empty");
    assert!(d.tabs().is_empty());
    fb20261229a_a_minimized_window_does_nothing(&mut d);
    // A look for a newer version would change the window.
    with_app(|app| app.change_settings(|s| s.check = false));
    for test in [
        an_original_goes_after_zooming_out,
        a_late_copy_is_dropped,
        an_original_goes_from_views_that_are_not_fitted,
        some_originals_stay,
    ] {
        test(&mut d);
    }

    let red = d.image("trip/IMG_20260101_120001.png", 3000, 2000, RED);
    let green = d.image("trip/IMG_20260101_120002.png", 3000, 2000, GREEN);
    let blue = d.image("other/海邊的藍色 夕陽.png", 1500, 1000, BLUE);
    let gold = d.image("other/z.png", 1000, 1400, GOLD);

    // One picture, then more: each gets a tab, and the last one is in front.
    d.open(&[&red]);
    d.shot("one");
    assert_eq!(d.tabs(), ["IMG_20260101_120001.png* 1/2"]);
    assert_eq!(d.color(0), RED);
    d.open(&[&blue, &gold]);
    d.shot("three-tabs");
    assert_eq!(
        d.tabs(),
        [
            "IMG_20260101_120001.png",
            "海邊的藍色 夕陽.png",
            "z.png* 1/2"
        ]
    );
    assert_eq!(d.color(0), GOLD);
    assert_eq!(d.ui.get_window_title(), "z.png — 1 / 2");
    // The same file again goes to its tab.
    d.open(&[&blue]);
    assert_eq!(d.tabs().len(), 3);
    assert_eq!(d.color(0), BLUE);

    // Zoom in on the first, look at another, come back: it is where it was.
    let (x, y) = d.tab(0);
    d.click(x, y, PointerEventButton::Left);
    assert_eq!(d.color(0), RED);
    let fitted = d.pane(0);
    d.wheel(300.0, 300.0, 8.0);
    let zoomed = d.pane(0);
    assert!(zoomed.can_pan && !fitted.can_pan);
    d.keys(&[Key::Control], Key::Tab);
    assert_eq!(d.color(0), BLUE);
    d.keys(&[Key::Control, Key::Shift], Key::Backtab);
    assert_eq!(d.color(0), RED);
    assert!(d.pane(0).can_pan);
    d.shot("zoomed-again");

    // The arrow keys change the picture of this tab only, and show the next one whole.
    d.keys(&[], Key::RightArrow);
    assert_eq!(d.tabs()[0], "IMG_20260101_120002.png* 2/2");
    assert_eq!(d.color(0), GREEN);
    assert!(!d.pane(0).can_pan);
    let _ = green;

    // Side by side.
    with_app(|app| app.join(1));
    d.shot("two-side-by-side");
    assert_eq!(
        d.tabs(),
        [
            "IMG_20260101_120002.png* 2/2",
            "+海邊的藍色 夕陽.png",
            "z.png"
        ]
    );
    assert_eq!((d.color(0), d.color(1)), (GREEN, BLUE));
    // They zoom together: the smaller copy as far as the larger one.
    d.wheel(200.0, 400.0, 10.0);
    d.shot("two-linked-zoom");
    assert!(d.pane(0).can_pan && d.pane(1).can_pan);
    let views = |d: &Driver| {
        let _ = d;
        let mut parts = Vec::new();
        with_app(|app| {
            for i in app.tabs.visible() {
                let view = app.tabs.get(i).unwrap().viewport().unwrap();
                parts.push((view.zoom(), view.visible().unwrap().0));
            }
        });
        parts
    };
    let both = views(&d);
    assert!(
        (both[0].0 * 3000.0 - both[1].0 * 1500.0).abs() < 1e-6,
        "{both:?}"
    );
    assert!(
        (both[0].1.x / 3000.0 - both[1].1.x / 1500.0).abs() < 1e-3,
        "{both:?}"
    );

    // Off: only the one under the pointer. On again: the others follow the active one.
    d.click(
        SIZE.width as f32 / SCALE / 2.0,
        SIZE.height as f32 / SCALE - 32.0,
        PointerEventButton::Left,
    );
    assert!(!d.ui.get_linked());
    d.wheel(900.0, 400.0, -30.0);
    d.shot("two-not-linked");
    assert!(d.pane(0).can_pan && !d.pane(1).can_pan);
    d.click(
        SIZE.width as f32 / SCALE / 2.0,
        SIZE.height as f32 / SCALE - 32.0,
        PointerEventButton::Left,
    );
    assert!(d.pane(0).can_pan && d.pane(1).can_pan);

    // A click chooses which one the arrow keys change.
    d.click(900.0, 200.0, PointerEventButton::Left);
    assert_eq!(d.ui.get_focused_pane(), 1);
    d.keys(&[], Key::LeftArrow);
    assert_eq!(d.color(1), GOLD);
    assert_eq!(d.color(0), GREEN);
    assert!(d.pane(1).can_pan, "it shows the same part as its neighbour");
    d.keys(&[], Key::RightArrow);

    // Three and four.
    with_app(|app| app.join(2));
    d.shot("three-side-by-side");
    d.open(&[&red]);
    with_app(|app| {
        app.select(0);
        app.join(3);
    });
    d.shot("four-side-by-side");
    assert_eq!(d.ui.get_panes().row_count(), 4);
    assert_eq!(
        [d.color(0), d.color(1), d.color(2), d.color(3)],
        [GREEN, BLUE, GOLD, RED]
    );

    // One leaves, one is closed, and then they are apart again.
    with_app(|app| app.leave(1));
    assert_eq!([d.color(0), d.color(1), d.color(2)], [GREEN, GOLD, RED]);
    assert_eq!(d.tabs().last().unwrap(), "海邊的藍色 夕陽.png");
    d.keys(&[Key::Control], "w");
    assert_eq!([d.color(0), d.color(1)], [GOLD, RED]);
    with_app(|app| app.separate(0));
    assert_eq!(d.ui.get_panes().row_count(), 1);
    assert_eq!(d.color(0), GOLD);
    d.shot("apart-again");

    // The same with the menu of a tab.
    let (x, y) = d.tab(2);
    d.click(x, y, PointerEventButton::Right);
    d.shot("menu");
    d.click(x + 30.0, y + 20.0, PointerEventButton::Left);
    d.shot("joined-from-menu");
    assert_eq!(d.tabs().len(), 3);
    assert_eq!((d.color(0), d.color(1)), (GOLD, BLUE));

    // Settings.
    d.keys(&[Key::Control], ",");
    d.shot("settings");
    assert!(d.ui.get_settings_open());
    let panel = SIZE.width as f32 / SCALE - 360.0;
    d.click(panel + 60.0, 110.0 + 20.0, PointerEventButton::Left);
    d.shot("settings-tabs-off");
    let saved = Settings::load(&d.dir.path().join("config/settings.txt"));
    assert!(!saved.tabs && !d.ui.get_tabs_setting());
    d.keys(&[], Key::Escape);
    assert!(!d.ui.get_settings_open());
    d.keys(&[], Key::RightArrow);
    assert_eq!(
        d.color(0),
        BLUE,
        "the arrow keys work again after the panel"
    );

    // A file that is gone, one that is no picture, and a folder that is gone.
    let damaged = d.dir.path().join("bad/not-a-picture.jpg");
    std::fs::create_dir_all(damaged.parent().unwrap()).unwrap();
    std::fs::write(&damaged, "text").unwrap();
    d.open(&[&damaged]);
    d.shot("damaged");
    assert!(d.pane(0).message.starts_with("無法開啟 not-a-picture.jpg"));
    with_app(|app| app.join(0));
    assert!(
        d.pane(0).message.starts_with("無法開啟"),
        "still said when it moves"
    );
    let at = d
        .tabs()
        .iter()
        .position(|tab| tab.contains("not-a-picture"))
        .unwrap();
    with_app(|app| {
        app.separate(at);
        let other = if at == 0 { 1 } else { 0 };
        app.select(other);
        app.join(at);
    });
    d.settle();
    let slot = (0..2)
        .find(|&i| !d.pane(i).message.is_empty())
        .expect("one pane says it");
    d.shot("damaged-beside-a-picture");
    with_app(|app| app.close(app.tabs.visible().start + 1 - slot));
    d.settle();
    assert_eq!(d.ui.get_panes().row_count(), 1);
    assert!(
        d.pane(0).message.starts_with("無法開啟"),
        "also in another place"
    );
    std::fs::remove_file(&damaged).unwrap();
    d.open(&[&damaged]);
    assert_eq!(d.pane(0).message, "找不到 not-a-picture.jpg");
    d.open(&[&d.dir.path().join("nowhere/a.jpg")]);
    d.shot("no-folder");
    assert!(d.pane(0).message.starts_with("無法開啟"));

    // Many tabs scroll, and the active one is in view.
    let files: Vec<PathBuf> = (0..30)
        .map(|i| {
            d.image(
                &format!("many/很長很長的檔名 photo number {i:03}.png"),
                60,
                40,
                GREEN,
            )
        })
        .collect();
    d.open(&files.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    d.shot("many-tabs");
    let end = SIZE.width as f32 / SCALE - 36.0 - 3.0 * 46.0 - 48.0;
    assert!(d.active_at(end - 20.0) && !d.active_at(20.0));
    d.keys(&[Key::Control], "1");
    d.shot("many-tabs-first");
    assert!(d.active_at(20.0) && !d.active_at(end - 20.0));
    d.keys(&[Key::Control], "9");
    let pictures = |d: &Driver| {
        let _ = d;
        let mut count = 0;
        with_app(|app| count = app.tabs.iter().filter(|pane| pane.holds_picture()).count());
        count
    };
    assert_eq!(
        pictures(&d),
        1,
        "tabs that are not on screen hold no picture"
    );
}
