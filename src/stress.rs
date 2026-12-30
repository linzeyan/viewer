//! Load tests, never run by `make check`. `docs/scripts/stress.sh` drives them.
//!
//! Each prints lines of `PERF {json}`. `file` runs once per process so the peak footprint it
//! reports belongs to that file alone.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::decode::{Target, decode};
use crate::folder::Folder;
use crate::render::{self, Pixels, Quality, Source};
use crate::viewport::{Size, Viewport};

/// A full-screen window on a 14-inch Retina display.
const WINDOW: Size = Size { w: 3024.0, h: 1890.0 };
const FIT: Target = Target::Fit { window: WINDOW, scale: 2.0 };

fn inputs() -> PathBuf {
    std::env::var_os("VIEWER_STRESS_DIR").expect("VIEWER_STRESS_DIR").into()
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// (now, highest so far) in MB.
#[cfg(target_os = "macos")]
pub fn footprint() -> (f64, f64) {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    let info = unsafe {
        let code = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast());
        assert_eq!(code, 0);
        info.assume_init()
    };
    let mb = |bytes: u64| bytes as f64 / 1048576.0;
    (mb(info.ri_phys_footprint), mb(info.ri_lifetime_max_phys_footprint))
}

#[cfg(target_os = "linux")]
pub fn footprint() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let mb = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name)).unwrap();
        line.trim().trim_end_matches("kB").trim().parse::<f64>().unwrap() / 1024.0
    };
    (mb("VmRSS:"), mb("VmHWM:"))
}

/// Private bytes, which the task manager calls committed memory. Wine doesn't count them:
/// stress-wine.sh reads the process from outside.
#[cfg(windows)]
pub fn footprint() -> (f64, f64) {
    use windows_sys::Win32::System::ProcessStatus::*;
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut info = PROCESS_MEMORY_COUNTERS_EX { cb: size, ..Default::default() };
    // SAFETY: `info` is as large as it is said to be.
    let ok = unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        GetProcessMemoryInfo(process, (&raw mut info).cast(), size)
    };
    assert_ne!(ok, 0);
    let mb = |bytes: usize| bytes as f64 / 1048576.0;
    (mb(info.PrivateUsage), mb(info.PeakPagefileUsage))
}

fn zoomed(source: &Source, zoom: f64) -> Viewport {
    let mut v = Viewport::fit(source.full, WINDOW);
    v.zoom_to(v.fit_zoom() * zoom, (WINDOW.w / 2.0, WINDOW.h / 2.0));
    v
}

/// One redraw: `Fast` runs on the UI thread, `Smooth` on the render thread.
fn present(source: &Source, view: &Viewport, quality: Quality) -> f64 {
    let (region, screen) = view.visible().unwrap();
    let start = Instant::now();
    let out = match (&source.vector, quality) {
        (Some(vector), Quality::Smooth) => render::rasterize(vector, region, screen.w, screen.h),
        _ => render::render(source, region, screen.w, screen.h, quality),
    };
    std::hint::black_box(out.to_image());
    ms(start)
}

#[test]
#[ignore = "load test"]
fn file() {
    let thread = std::thread::Builder::new().stack_size(crate::worker::STACK);
    thread.spawn(open_and_zoom).unwrap().join().unwrap();
}

fn open_and_zoom() {
    let name = std::env::var("CASE").expect("CASE");
    let path = inputs().join(&name);
    let start = Instant::now();
    let fitted = decode(&path, FIT);
    let fit_ms = ms(start);
    let (now, peak) = footprint();
    let source = match fitted {
        Ok(source) => source,
        Err(e) => {
            println!(r#"PERF {{"item":"{name} refused","ms":{fit_ms:.1},"peak_mb":{peak:.0}}}"#);
            return println!("{name}: {e:?}");
        }
    };
    let kept = format!("{}x{}", source.pixels.width(), source.pixels.height());
    println!(r#"PERF {{"item":"{name} fit","ms":{fit_ms:.1},"peak_mb":{peak:.0},"then_mb":{now:.0},"size":"{kept}"}}"#);
    if source.vector.is_none() {
        drop(source);
        let start = Instant::now();
        let source = decode(&path, Target::Full).unwrap();
        let full_ms = ms(start);
        let (now, peak) = footprint();
        println!(r#"PERF {{"item":"{name} full","ms":{full_ms:.1},"peak_mb":{peak:.0},"then_mb":{now:.0}}}"#);
        views(&name, &source);
    } else {
        views(&name, &source);
    }
}

fn views(name: &str, source: &Source) {
    for zoom in [1.02, 2.0, 8.0] {
        let view = zoomed(source, zoom);
        if view.is_fitted() {
            continue;
        }
        let fast = median((0..9).map(|_| present(source, &view, Quality::Fast)).collect());
        let smooth = median((0..5).map(|_| present(source, &view, Quality::Smooth)).collect());
        println!(r#"PERF {{"item":"{name} zoom {zoom}x","moving_ms":{fast:.1},"settled_ms":{smooth:.1}}}"#);
    }
    println!(r#"PERF {{"item":"{name} after zooming","then_mb":{:.0}}}"#, footprint().0);
}

#[test]
#[ignore = "load test"]
fn animations() {
    let window = Size { w: 1800.0, h: 1100.0 };
    for name in ["anim-800.gif", "anim-1440.gif", "anim-4k.gif", "anim-1080.webp", "anim-1440.webp"] {
        let cpu = cpu_seconds();
        let start = Instant::now();
        let frames = crate::anim::play(inputs().join(name));
        let (mut shown, mut on_ui) = (0.0, Vec::new());
        while start.elapsed() < Duration::from_secs(4) {
            let frame = frames.recv().unwrap();
            let full = Size { w: frame.pixels.width() as f64, h: frame.pixels.height() as f64 };
            let source = Source { pixels: Pixels::Rgba(frame.pixels), full, vector: None };
            let view = Viewport::fit(full, window);
            on_ui.push(if view.fit_zoom() < 1.0 { present(&source, &view, Quality::Smooth) } else { 0.0 });
            shown += 1.0;
        }
        let (total, now) = (cpu_seconds() - cpu, footprint().0);
        println!(
            r#"PERF {{"item":"{name} playing","cpu_ms_per_frame":{:.1},"ui_ms_per_frame":{:.1},"fps":{:.0},"then_mb":{now:.0}}}"#,
            total * 1000.0 / shown,
            median(on_ui),
            shown / start.elapsed().as_secs_f64(),
        );
    }
}

#[cfg(target_os = "linux")]
pub fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
    // User and system time, in ticks of 10 ms.
    fields[11..13].iter().map(|ticks| ticks.parse::<f64>().unwrap() / 100.0).sum()
}

#[cfg(windows)]
pub fn cpu_seconds() -> f64 {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::*};
    let mut times = [FILETIME::default(); 4];
    let [created, ended, kernel, user] = &mut times;
    // SAFETY: four places for four times.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), created, ended, kernel, user) };
    assert_ne!(ok, 0);
    let secs = |t: &FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64 / 1e7;
    secs(&times[2]) + secs(&times[3])
}

#[cfg(target_os = "macos")]
pub fn cpu_seconds() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Flipping through mixed photos: memory must stay level.
#[test]
#[ignore = "load test"]
fn flip() {
    let names = ["jpg12.jpg", "png-shot.png", "webp24.webp", "icon.svg", "jpg48.jpg", "small.png"];
    let mut kept = None;
    for round in 0..10 {
        for name in names {
            kept = Some(decode(&inputs().join(name), FIT).unwrap());
        }
        let (now, peak) = footprint();
        println!(r#"PERF {{"item":"flip after {} images","then_mb":{now:.0},"peak_mb":{peak:.0}}}"#, (round + 1) * names.len());
    }
    drop(kept);
}

/// Random damage in every format: a panic would end the decode thread, and with it every
/// later image.
#[test]
#[ignore = "load test"]
fn damaged() {
    use image::ImageFormat::*;
    std::panic::set_hook(Box::new(|_| {}));
    let photo = image::RgbImage::from_fn(97, 61, |x, y| image::Rgb([x as u8 * 2, y as u8 * 3, (x * y) as u8]));
    let dir = tempfile::tempdir().unwrap();
    let mut seed = 1_u64;
    let mut random = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as usize % below
    };
    for format in [Jpeg, Png, Gif, WebP, Tiff, Bmp] {
        let mut good = std::io::Cursor::new(Vec::new());
        photo.write_to(&mut good, format).unwrap();
        let (good, path) = (good.into_inner(), dir.path().join("damaged"));
        let (mut opened, mut slowest, mut panics) = (0, 0.0_f64, Vec::new());
        for _ in 0..3000 {
            let mut bytes = good.clone();
            for _ in 0..=random(4) {
                // Headers matter most, so half the damage goes there.
                let within = if random(2) == 0 { bytes.len().min(200) } else { bytes.len() };
                bytes[random(within)] = random(256) as u8;
            }
            std::fs::write(&path, &bytes).unwrap();
            let start = Instant::now();
            match std::panic::catch_unwind(|| decode(&path, FIT)) {
                Ok(result) => opened += result.is_ok() as usize,
                Err(e) => panics.push(e.downcast_ref::<String>().cloned().unwrap_or_default()),
            }
            slowest = slowest.max(ms(start));
        }
        let peak = footprint().1;
        println!(
            r#"PERF {{"item":"3000 damaged {format:?}","opened":{opened},"panics":{},"slowest_ms":{slowest:.0},"peak_mb":{peak:.0}}}"#,
            panics.len()
        );
        panics.dedup();
        panics.iter().take(5).for_each(|p| println!("panicked: {p}"));
    }
}

#[test]
#[ignore = "load test"]
fn folder() {
    let dir = tempfile::tempdir().unwrap();
    let mut made = 0;
    for count in [1_000, 10_000, 50_000] {
        while made < count {
            // Scattered numbering so sorting has work to do.
            let n = made * 7919 % 100_003;
            std::fs::write(dir.path().join(format!("IMG_2026{:02}_{n}.jpg", n % 12)), b"").unwrap();
            made += 1;
        }
        let first = dir.path().join("IMG_202600_0.jpg");
        let times = (0..5).map(|_| {
            let start = Instant::now();
            std::hint::black_box(Folder::open(Path::new(&first)).unwrap());
            ms(start)
        });
        println!(r#"PERF {{"item":"folder of {count}","open_ms":{:.1}}}"#, median(times.collect()));
    }
    let mut folder = Folder::open(&dir.path().join("IMG_202600_0.jpg")).unwrap();
    let start = Instant::now();
    for _ in 0..10_000 {
        folder.remove_current(1);
    }
    println!(r#"PERF {{"item":"removing 10000 deleted files","ms":{:.1}}}"#, ms(start));
}
