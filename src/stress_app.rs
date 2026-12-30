//! Load tests of the whole app in a window that only exists in memory, never run by `make check`.
//! `docs/scripts/stress-linux.sh` drives them, each in a process of its own.

use super::*;
use crate::stress::{cpu_seconds, footprint};
use crate::tabs::MAX_PANES;

/// What the user waits for: the change itself, then the window drawn again.
#[derive(Default)]
struct Steps {
    change: Vec<f64>,
    draw: Vec<f64>,
}

impl Steps {
    fn run(&mut self, d: &Driver, change: impl FnOnce(&mut App)) {
        let start = Instant::now();
        with_app(change);
        self.change.push(ms(start));
        let start = Instant::now();
        d.pixels();
        self.draw.push(ms(start));
        d.turn();
    }

    fn report(&mut self, item: &str) {
        let [change, draw] = [&mut self.change, &mut self.draw].map(|times| {
            times.sort_by(f64::total_cmp);
            (times[times.len() / 2], times[times.len() - 1])
        });
        println!(
            r#"PERF {{"item":"{item}","n":{},"change_p50_ms":{:.2},"change_max_ms":{:.2},"draw_p50_ms":{:.2},"draw_max_ms":{:.2}}}"#,
            self.change.len(),
            change.0,
            change.1,
            draw.0,
            draw.1
        );
        *self = Self::default();
    }
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

/// `settle`, and until nothing is being decoded or drawn in the background either.
fn finish(d: &mut Driver) {
    let mut quiet = 0;
    while quiet < 2 {
        d.settle();
        let cpu = cpu_seconds();
        std::thread::sleep(Duration::from_millis(150));
        quiet = if cpu_seconds() - cpu > 0.02 {
            0
        } else {
            quiet + 1
        };
    }
}

fn state(item: &str) {
    // Only Linux tells the names of the threads.
    let threads = std::fs::read_dir("/proc/self/task").map_or(String::new(), |tasks| {
        let names = tasks
            .flatten()
            .map(|task| std::fs::read_to_string(task.path().join("comm")));
        let count = names
            .flatten()
            .filter(|name| name.trim() == "animation")
            .count();
        format!(r#""animations":{count},"#)
    });
    let (now, peak) = footprint();
    with_app(|app| {
        let held = app.tabs.iter().filter(|pane| pane.holds_picture()).count();
        println!(
            r#"PERF {{"item":"{item}","n":{},"held":{held},{threads}"then_mb":{now:.0},"peak_mb":{peak:.0}}}"#,
            app.tabs.len()
        );
    });
}

fn inputs(name: &str) -> PathBuf {
    let dir = std::env::var_os("VIEWER_STRESS_DIR").expect("VIEWER_STRESS_DIR");
    PathBuf::from(dir).join(name)
}

/// A GIF never settles.
fn play(d: &Driver) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        d.turn();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// `count` names for the same photo of 1920×1080, all in one folder.
fn photos(d: &Driver, count: usize) -> Vec<PathBuf> {
    let first = d.image("many/IMG_00000.png", 1920, 1080, [20, 90, 160]);
    let name = |i: usize| first.with_file_name(format!("IMG_{i:05}.png"));
    let mut source = first.clone();
    // Not made in order, so that sorting has work to do.
    for i in (0..count).map(|i| i * 7919 % count).filter(|&i| i > 0) {
        // NTFS takes 1,024 names for one file.
        if std::fs::hard_link(&source, name(i)).is_err() {
            std::fs::copy(&source, name(i)).unwrap();
            source = name(i);
        }
    }
    (0..count).map(name).collect()
}

#[test]
#[ignore = "load test"]
fn tabs_200() {
    let mut d = Driver::new();
    let files = photos(&d, 199);
    let mut steps = Steps::default();
    with_app(|app| app.open(vec![inputs("anim-1440.gif")]));
    play(&d);
    state("200 tabs: a GIF in front");
    for (i, file) in files.iter().enumerate() {
        steps.run(&d, |app| app.open(vec![file.clone()]));
        d.settle();
        if (i + 2) % 50 == 0 {
            state(&format!("200 tabs: {} open", i + 2));
        }
    }
    steps.report("200 tabs: open one");
    for i in 0..200 {
        steps.run(&d, |app| app.step(1));
        if i == 0 {
            play(&d);
            state("200 tabs: the GIF in front again");
        } else {
            d.settle();
        }
        if (i + 1) % 50 == 0 {
            state(&format!("200 tabs: after {} switches", i + 1));
        }
    }
    assert_eq!(d.ui.get_active_tab(), 199);
    steps.report("200 tabs: switch");
    // Held down: the next switch comes before the picture is there.
    for _ in 0..200 {
        steps.run(&d, |app| app.step(1));
    }
    assert_eq!(d.ui.get_active_tab(), 199);
    steps.report("200 tabs: switch, key held");
    d.settle();
    d.pixels();
    let (cpu, mut drawn) = (cpu_seconds(), 0);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        d.turn();
        d.window.draw_if_needed(|_| drawn += 1);
        std::thread::sleep(Duration::from_millis(10));
    }
    println!(
        r#"PERF {{"item":"200 tabs: idle","drawn":{drawn},"cpu_pct":{:.1}}}"#,
        (cpu_seconds() - cpu) / start.elapsed().as_secs_f64() * 100.0
    );
    for i in 0..199 {
        steps.run(&d, |app| app.close(app.tabs.active()));
        if (i + 1) % 50 == 0 {
            d.settle();
            state(&format!("200 tabs: after {} closed", i + 1));
        }
    }
    steps.report("200 tabs: close");
    assert_eq!(d.tabs().len(), 1);
}

#[test]
#[ignore = "load test"]
fn neighbours_in_a_folder_of_10000() {
    neighbours(10_000);
}

#[test]
#[ignore = "load test"]
fn neighbours_in_a_folder_of_50000() {
    neighbours(50_000);
}

fn neighbours(count: usize) {
    let mut d = Driver::new();
    let files = photos(&d, count);
    let mut steps = Steps::default();
    let done = |steps: &mut Steps, what: &str| {
        steps.report(&format!("folder of {count}, unsorted: {what}"))
    };
    steps.run(&d, |app| app.open(files[4000..4200].to_vec()));
    done(&mut steps, "open 200 tabs at once");
    d.settle();
    assert!(
        d.tabs()[199].ends_with(&format!("4200/{count}")),
        "{}",
        d.tabs()[199]
    );
    for _ in 0..50 {
        steps.run(&d, |app| app.step(1));
        d.settle();
    }
    done(&mut steps, "switch");
    // Tabs 50 to 53, with the first of them in front.
    for _ in 1..MAX_PANES {
        with_app(|app| app.join(app.tabs.active()));
    }
    d.settle();
    assert_eq!(d.ui.get_panes().row_count(), MAX_PANES);
    for _ in 0..20 {
        steps.run(&d, |app| app.select(0));
        d.settle();
        steps.change.pop();
        steps.draw.pop();
        steps.run(&d, |app| app.select(50));
        d.settle();
        assert_eq!(d.ui.get_panes().row_count(), MAX_PANES);
    }
    done(&mut steps, "switch to 4 side by side");
    for i in 0..1000 {
        steps.run(&d, |app| app.navigate(if i < 500 { 1 } else { -1 }));
    }
    done(&mut steps, "arrow key held");
    d.settle();
    state(&format!("folder of {count}, unsorted: at the end"));
}

#[test]
#[ignore = "load test"]
fn a_thousand_files_handed_over() {
    let mut d = Driver::new();
    let files = photos(&d, 1000);
    let mut steps = Steps::default();
    d.open(&[&files[0]]);
    for _ in 0..20 {
        steps.run(&d, |app| app.navigate(1));
    }
    steps.report("1 tab: arrow key");
    assert_eq!(d.tabs(), ["IMG_00020.png* 21/1000"]);
    with_app(|app| app.navigate(-20));
    steps.run(&d, |app| app.open(files.clone()));
    steps.report("1000 files at once");
    d.settle();
    state("1000 files at once, after");
    assert_eq!(d.tabs().len(), 1000);
    steps.run(&d, |app| app.open(files.clone()));
    steps.report("1000 files at once, all open already");
    for _ in 0..20 {
        steps.run(&d, |app| app.navigate(-1));
    }
    steps.report("1000 tabs: arrow key");
    for _ in 0..20 {
        steps.run(&d, |app| app.step(1));
    }
    steps.report("1000 tabs: switch");
    d.settle();
    while d.tabs().len() > 1 {
        with_app(|app| app.close(app.tabs.len() - 1));
        d.turn();
    }
    d.settle();
    state("1000 tabs closed");
    let start = Instant::now();
    for file in &files {
        steps.run(&d, |app| app.open(vec![file.clone()]));
    }
    println!(
        r#"PERF {{"item":"1000 files one by one, all","ms":{:.0}}}"#,
        ms(start)
    );
    steps.report("1000 files one by one");
    d.settle();
    state("1000 files one by one, after");
    assert_eq!(d.tabs().len(), 1000);
}

/// Whether each of the first `count` panes has the picture in full, as zooming in needs it.
fn originals(count: usize) -> bool {
    let mut all = false;
    with_app(|app| all = app.tabs.iter().take(count).all(Pane::holds_original));
    all
}

#[test]
#[ignore = "load test"]
fn four_large_photos_side_by_side() {
    let mut d = Driver::new();
    let photo = inputs("jpg48.jpg");
    let files: Vec<PathBuf> = (0..5)
        .map(|i| d.dir.path().join(format!("{i}.jpg")))
        .inspect(|file| {
            std::fs::copy(&photo, file).unwrap();
        })
        .collect();
    let mut steps = Steps::default();
    with_app(|app| app.open(files.clone()));
    with_app(|app| app.select(0));
    for _ in 1..MAX_PANES {
        with_app(|app| app.join(app.tabs.active()));
    }
    d.settle();
    assert_eq!(d.ui.get_panes().row_count(), MAX_PANES);
    finish(&mut d);
    state("4 x 48 MP: fitted");
    let resize = |d: &mut Driver, steps: &mut Steps| {
        for i in 0..60 {
            let size = PhysicalSize::new(SIZE.width - 10 * (i % 30), SIZE.height - 5 * (i % 30));
            let start = Instant::now();
            d.window.set_size(size);
            d.turn();
            steps.change.push(ms(start));
            let start = Instant::now();
            d.pixels();
            steps.draw.push(ms(start));
        }
        d.window.set_size(SIZE);
        d.settle();
    };
    resize(&mut d, &mut steps);
    steps.report("4 x 48 MP: resize, fitted");
    assert!(!originals(4));
    finish(&mut d);
    state("4 x 48 MP: resized, fitted");
    d.wheel(300.0, 200.0, 14.0);
    finish(&mut d);
    state("4 x 48 MP: zoomed in");
    assert!(originals(4));
    for i in 0..60 {
        steps.run(&d, |app| {
            app.change_view(0, |pane, s| {
                pane.pan_by(if i < 30 { 6.0 } else { -6.0 }, 3.0, s)
            })
        });
    }
    steps.report("4 x 48 MP: drag, linked");
    d.settle();
    resize(&mut d, &mut steps);
    steps.report("4 x 48 MP: resize, zoomed in");
    finish(&mut d);
    state("4 x 48 MP: resized, zoomed in");
    d.wheel(300.0, 200.0, -30.0);
    finish(&mut d);
    state("4 x 48 MP: zoomed out again");
    d.skipped.set(d.skipped.get() + Duration::from_secs(6));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let turn = Instant::now();
        d.turn();
        steps.change.push(ms(turn));
        let draw = Instant::now();
        d.pixels();
        steps.draw.push(ms(draw));
    }
    steps.report("4 x 48 MP: the 5th second after zooming out");
    finish(&mut d);
    state("4 x 48 MP: 6 s after zooming out");
    for i in 0..10 {
        with_app(|app| app.select(if i % 2 == 0 { 4 } else { 0 }));
        d.settle();
    }
    finish(&mut d);
    state("4 x 48 MP: after 5 times away and back");
    with_app(|app| app.select(4));
    finish(&mut d);
    state("4 x 48 MP: another tab in front");
}

const SAVES: usize = 500;

/// One of the two viewers of the next test.
#[test]
#[ignore = "started by two_viewers_save_settings"]
fn save_settings() {
    let Some(file) = std::env::var_os("SETTINGS_FILE").map(PathBuf::from) else {
        return;
    };
    let mine = std::env::var("MINE").unwrap() == "found";
    let mut settings = Settings::load(&file);
    let (mut lost, mut errors, mut slowest) = (0, 0, 0.0_f64);
    for i in 1..=SAVES {
        let value = i.to_string();
        let start = Instant::now();
        let saved = settings.change(&file, |s| {
            let field = if mine { &mut s.found } else { &mut s.skipped };
            // The other viewer never changes this one.
            lost += usize::from(i > 1 && *field != (i - 1).to_string());
            *field = value;
        });
        slowest = slowest.max(ms(start));
        errors += usize::from(saved.is_err());
    }
    println!("RESULT {lost} {errors} {slowest}");
}

#[test]
#[ignore = "load test"]
fn two_viewers_save_settings() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.txt");
    let start = Instant::now();
    let children = ["found", "skipped"].map(|mine| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "ui_tests::stress_app::save_settings",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("SETTINGS_FILE", &file)
            .env("MINE", mine)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    });
    let mut totals = [0.0; 3];
    for child in children {
        let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        let numbers = out
            .lines()
            .find_map(|line| line.split_once("RESULT "))
            .expect("a result")
            .1;
        for (total, number) in totals.iter_mut().zip(numbers.split(' ')) {
            *total += number.parse::<f64>().unwrap();
        }
    }
    let left = std::fs::read_dir(dir.path()).unwrap().count() - 1;
    println!(
        r#"PERF {{"item":"2 viewers save settings","n":{},"lost":{},"errors":{},"left_files":{left},"slowest_ms":{:.1},"ms":{:.0}}}"#,
        2 * SAVES,
        totals[0],
        totals[1],
        totals[2],
        ms(start)
    );
}

/// Files from other processes, as Explorer starts them: all with one, one after the other, and
/// 30 processes at the same moment. There is no real window here, so each is told to open its
/// files itself; the first viewer has them all the same.
#[cfg(windows)]
#[test]
#[ignore = "load test"]
fn files_from_other_viewers() {
    let mut d = Driver::new();
    let files = photos(&d, 1000);
    assert!(crate::instance::start(), "another viewer is running");
    let count = |d: &Driver| d.ui.get_tabs().row_count();
    let part = files.len() / 30;
    let runs: [(&str, Vec<&[PathBuf]>, bool); 3] = [
        ("1000 files from one viewer", vec![&files], false),
        ("1000 files from viewers one by one", vec![&files], true),
        (
            "990 files from 30 viewers at once",
            files.chunks_exact(part).collect(),
            true,
        ),
    ];
    for (item, parts, singly) in runs {
        let start = Instant::now();
        let mut children: Vec<Child> = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let list = d.dir.path().join(format!("list-{i}"));
                let lines: Vec<&str> = part.iter().map(|file| file.to_str().unwrap()).collect();
                std::fs::write(&list, lines.join("\n")).unwrap();
                Command::new(std::env::current_exe().unwrap())
                    .args(["ui_tests::stress_app::later_viewer", "--exact", "--ignored"])
                    .env("LIST", list)
                    .env("SINGLY", singly.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let mut stall = 0.0_f64;
        while children
            .iter_mut()
            .any(|child| child.try_wait().unwrap().is_none())
        {
            let turn = Instant::now();
            d.turn();
            d.window.draw_if_needed(|renderer| {
                let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(SIZE.width, SIZE.height);
                renderer.render(buffer.make_mut_slice(), SIZE.width as usize);
            });
            stall = stall.max(ms(turn));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            children
                .iter_mut()
                .all(|child| child.wait().unwrap().success())
        );
        let all = ms(start);
        d.settle();
        let expected = parts.iter().map(|part| part.len()).sum::<usize>();
        println!(
            r#"PERF {{"item":"{item}","n":{},"lost":{},"ms":{all:.0},"ui_stall_max_ms":{stall:.1},"then_mb":{:.0}}}"#,
            parts.len(),
            expected - count(&d),
            footprint().0
        );
        while count(&d) > 1 {
            with_app(|app| app.close(app.tabs.len() - 1));
            d.turn();
        }
        with_app(|app| drop(app.tabs.remove(0)));
        with_app(App::layout);
        assert_eq!(count(&d), 0);
    }
}

#[cfg(windows)]
#[test]
#[ignore = "started by files_from_other_viewers"]
fn later_viewer() {
    let Some(list) = std::env::var_os("LIST") else {
        return;
    };
    let files: Vec<PathBuf> = std::fs::read_to_string(list)
        .unwrap()
        .lines()
        .map(PathBuf::from)
        .collect();
    let size = if std::env::var("SINGLY").unwrap() == "true" {
        1
    } else {
        files.len()
    };
    for part in files.chunks(size) {
        crate::instance::hand_over(part);
    }
}

/// A slow answer to 「檢查更新」, then a download that is cut off. Needs a build with
/// `VIEWER_RELEASES=http://127.0.0.1:8765`.
#[cfg(windows)]
#[test]
#[ignore = "load test"]
fn update_with_a_slow_server() {
    use std::io::{BufRead, BufReader, Write};
    assert_eq!(
        option_env!("VIEWER_RELEASES"),
        Some("http://127.0.0.1:8765")
    );
    let server = std::net::TcpListener::bind("127.0.0.1:8765").unwrap();
    std::thread::spawn(move || {
        let list = format!(
            "99.0.0\n{}  viewer-99.0.0-windows-x64.exe\n",
            "0".repeat(64)
        )
        .into_bytes();
        for mut stream in server.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().unwrap())
                .lines()
                .map_while(Result::ok);
            let is_list = lines.next().unwrap_or_default().contains("latest.txt");
            lines.find(|line| line.is_empty());
            let body = if is_list {
                list.clone()
            } else {
                vec![7; 12 << 20]
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // The last piece of the program never comes.
            for piece in body
                .chunks(body.len().div_ceil(100))
                .take(if is_list { 100 } else { 80 })
            {
                let _ = stream.write_all(piece);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    let mut d = Driver::new();
    let photo = photos(&d, 1);
    d.open(&[&photo[0]]);
    d.ui.set_settings_open(true);
    type Start = fn(&mut App);
    let runs: [(&str, Start, &str); 2] = [
        ("check", App::check_now, "有新版 99.0.0"),
        ("download", App::update_now, "和發行的不同"),
    ];
    for (item, start_it, end) in runs {
        let (start, mut stall, mut seen) = (Instant::now(), 0.0_f64, Vec::new());
        with_app(start_it);
        loop {
            let turn = Instant::now();
            d.turn();
            with_app(|app| app.change_view(0, |pane, s| pane.zoom_by(6.0, 300.0, 300.0, s)));
            stall = stall.max(ms(turn));
            let update = d.ui.get_update();
            if seen.last() != Some(&update.status) {
                seen.push(update.status.clone());
            }
            if !update.busy {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(seen[seen.len() - 1].contains(end), "{seen:?}");
        println!(
            r#"PERF {{"item":"slow server, {item}","ms":{:.0},"messages":{},"ui_stall_max_ms":{stall:.1}}}"#,
            ms(start),
            seen.len()
        );
    }
}
