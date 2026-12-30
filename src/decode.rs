use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use fast_image_resize as fr;
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ImageDecoder, ImageReader};
use resvg::usvg;
use resvg::usvg::fontdb;
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

use crate::render::{Pixels, Source, Vector, rasterize};
use crate::viewport::{ImageRect, Size, Viewport};

/// About 3 GB decoded, five times the largest phone photo. Checked before allocating: a
/// damaged header can claim any size.
const MAX_PIXELS: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// Downscale to what a fitted view in a window of this many physical pixels shows.
    /// `scale` is the window's scale factor, which sets the size of an SVG unit.
    Fit { window: Size, scale: f64 },
    Full,
}

#[derive(Debug)]
pub enum DecodeError {
    NotFound,
    Failed(String),
}

pub struct Request {
    /// Which picture of the window it is for, and the number to give back with the result.
    pub slot: usize,
    pub load: u64,
    pub path: PathBuf,
    pub target: Target,
}

pub fn is_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

pub fn decode(path: &Path, target: Target) -> Result<Source, DecodeError> {
    if is_svg(path) {
        return decode_svg(path, target);
    }
    match target {
        Target::Fit { window, .. } => decode_fitted(path, window),
        Target::Full => decode_full(path),
    }
}

/// Only the window-sized copy is kept. It is scaled in the file's own pixel format and turned
/// upright afterwards, so the original exists once however it is stored.
fn decode_fitted(path: &Path, window: Size) -> Result<Source, DecodeError> {
    let mut decoder = open(path)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(failed)?;
    let on_side = matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let turn = |(w, h)| if on_side { (h, w) } else { (w, h) };
    let (w, h) = turn((image.width(), image.height()));
    let full = Size { w: w as f64, h: h as f64 };
    if let Some((_, screen)) = Viewport::fit(full, window).visible()
        && (screen.w < w || screen.h < h)
    {
        let (w, h) = turn((screen.w, screen.h));
        image = shrink(image, w, h).map_err(|e| DecodeError::Failed(e.to_string()))?;
    }
    image.apply_orientation(orientation);
    Ok(Source { pixels: to_pixels(image), full, vector: None })
}

fn shrink(mut image: DynamicImage, w: u32, h: u32) -> Result<DynamicImage, Box<dyn Error>> {
    let color = image.color();
    // 16-bit and float files: the resizer's own scratch space would be as deep as they are.
    if color.bytes_per_pixel() > 4 {
        image = if color.has_alpha() {
            image.into_rgba8().into()
        } else {
            image.into_rgb8().into()
        };
    }
    let mut small = DynamicImage::new(w, h, image.color());
    let options = fr::ResizeOptions::new()
        .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3))
        .use_alpha(false);
    // Weighting by alpha here instead of in the resizer, which copies the whole image for it.
    let alpha = fr::MulDiv::new();
    if color.has_alpha() {
        alpha.multiply_alpha_inplace(&mut image)?;
    }
    fr::Resizer::new().resize(&image, &mut small, &options)?;
    if color.has_alpha() {
        alpha.divide_alpha_inplace(&mut small)?;
    }
    Ok(small)
}

fn decode_svg(path: &Path, target: Target) -> Result<Source, DecodeError> {
    let data = std::fs::read(path).map_err(io_error)?;
    let tree = usvg::Tree::from_data(&data, &svg_options(FALLBACK_FAMILY))
        .map_err(|e| DecodeError::Failed(e.to_string()))?;
    let (window, units) = match target {
        Target::Fit { window, scale } => (Some(window), scale),
        Target::Full => (None, 1.0),
    };
    let size = tree.size();
    let full = Size {
        w: size.width() as f64 * units,
        h: size.height() as f64 * units,
    };
    let (w, h) = window
        .and_then(|window| Viewport::fit(full, window).visible())
        .map_or((full.w.ceil() as u32, full.h.ceil() as u32), |(_, s)| (s.w, s.h));
    let vector = Vector {
        tree: Arc::new(tree),
        units,
    };
    let whole = ImageRect {
        x: 0.0,
        y: 0.0,
        w: full.w,
        h: full.h,
    };
    Ok(Source {
        pixels: rasterize(&vector, whole, w.max(1), h.max(1)),
        full,
        vector: Some(vector),
    })
}

/// Text whose fonts aren't installed uses the system's Traditional Chinese UI font.
/// usvg would otherwise fall back to Times New Roman, and take missing glyphs from
/// whichever font it scans first (MingLiU on Windows).
#[cfg(windows)]
const FALLBACK_FAMILY: &str = "Microsoft JhengHei";
#[cfg(not(windows))]
const FALLBACK_FAMILY: &str = "PingFang TC";

/// Loaded once, the first time an SVG has text: few do, and scanning the font directories
/// takes tens of milliseconds.
fn system_fonts() -> Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    let load = || {
        let mut fonts = fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    };
    FONTS.get_or_init(load).clone()
}

/// Takes the family as a parameter so tests can use one that the machine has: CI runners
/// don't install PingFang.
fn svg_options(fallback: &'static str) -> usvg::Options<'static> {
    usvg::Options {
        font_family: fallback.to_owned(),
        font_resolver: usvg::FontResolver {
            select_font: Box::new(move |font, db| {
                if db.is_empty() {
                    *db = system_fonts();
                }
                select_font(font, db, fallback)
            }),
            select_fallback: select_fallback(fallback),
        },
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// usvg's default selector, with the fallback family tried before its last resort (serif).
fn select_font(
    font: &usvg::Font,
    db: &fontdb::Database,
    fallback: &str,
) -> Option<fontdb::ID> {
    let mut families: Vec<fontdb::Family> = font
        .families()
        .iter()
        .map(|family| match family {
            usvg::FontFamily::Serif => fontdb::Family::Serif,
            usvg::FontFamily::SansSerif => fontdb::Family::SansSerif,
            usvg::FontFamily::Cursive => fontdb::Family::Cursive,
            usvg::FontFamily::Fantasy => fontdb::Family::Fantasy,
            usvg::FontFamily::Monospace => fontdb::Family::Monospace,
            usvg::FontFamily::Named(name) => fontdb::Family::Name(name),
        })
        .collect();
    families.extend([fontdb::Family::Name(fallback), fontdb::Family::Serif]);
    let stretch = match font.stretch() {
        usvg::FontStretch::UltraCondensed => fontdb::Stretch::UltraCondensed,
        usvg::FontStretch::ExtraCondensed => fontdb::Stretch::ExtraCondensed,
        usvg::FontStretch::Condensed => fontdb::Stretch::Condensed,
        usvg::FontStretch::SemiCondensed => fontdb::Stretch::SemiCondensed,
        usvg::FontStretch::Normal => fontdb::Stretch::Normal,
        usvg::FontStretch::SemiExpanded => fontdb::Stretch::SemiExpanded,
        usvg::FontStretch::Expanded => fontdb::Stretch::Expanded,
        usvg::FontStretch::ExtraExpanded => fontdb::Stretch::ExtraExpanded,
        usvg::FontStretch::UltraExpanded => fontdb::Stretch::UltraExpanded,
    };
    let style = match font.style() {
        usvg::FontStyle::Normal => fontdb::Style::Normal,
        usvg::FontStyle::Italic => fontdb::Style::Italic,
        usvg::FontStyle::Oblique => fontdb::Style::Oblique,
    };
    db.query(&fontdb::Query {
        families: &families,
        weight: fontdb::Weight(font.weight()),
        stretch,
        style,
    })
}

/// For a character the chosen font lacks, prefers the fallback family in the same weight;
/// usvg's default picks the first font that has it.
fn select_fallback(fallback: &'static str) -> usvg::FallbackSelectionFn<'static> {
    let default = usvg::FontResolver::default_fallback_selector();
    Box::new(move |c, used, db| {
        let weight = used.first().and_then(|id| db.face(*id)).map(|face| face.weight);
        let preferred = db.query(&fontdb::Query {
            families: &[fontdb::Family::Name(fallback)],
            weight: weight.unwrap_or_default(),
            ..Default::default()
        });
        match preferred {
            Some(id) if !used.contains(&id) && has_char(db, id, c) => Some(id),
            _ => default(c, used, db),
        }
    })
}

fn has_char(db: &fontdb::Database, id: fontdb::ID, c: char) -> bool {
    db.with_face_data(id, |data, index| {
        ttf_parser::Face::parse(data, index).is_ok_and(|face| face.glyph_index(c).is_some())
    }) == Some(true)
}

fn open(path: &Path) -> Result<impl ImageDecoder, DecodeError> {
    let decoder = ImageReader::open(path)
        .map_err(io_error)?
        .with_guessed_format()
        .map_err(io_error)?
        .into_decoder()
        .map_err(failed)?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(DecodeError::Failed(format!("圖片太大：{w} × {h}，上限 10 億像素")));
    }
    Ok(decoder)
}

fn decode_full(path: &Path) -> Result<Source, DecodeError> {
    let mut decoder = open(path)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (w, h) = decoder.dimensions();
    // Decode straight into the buffer Slint will use when no conversion is needed,
    // so a 48MP photo doesn't briefly exist twice.
    let pixels = match decoder.color_type() {
        ColorType::Rgb8 if orientation == Orientation::NoTransforms => {
            let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
            decoder.read_image(buf.make_mut_bytes()).map_err(failed)?;
            Pixels::Rgb(buf)
        }
        ColorType::Rgba8 if orientation == Orientation::NoTransforms => {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
            decoder.read_image(buf.make_mut_bytes()).map_err(failed)?;
            Pixels::Rgba(buf)
        }
        _ => {
            let mut image = DynamicImage::from_decoder(decoder).map_err(failed)?;
            image.apply_orientation(orientation);
            to_pixels(image)
        }
    };
    let full = Size {
        w: pixels.width() as f64,
        h: pixels.height() as f64,
    };
    Ok(Source { pixels, full, vector: None })
}

fn to_pixels(image: DynamicImage) -> Pixels {
    let (w, h) = (image.width(), image.height());
    if image.color().has_alpha() {
        Pixels::Rgba(SharedPixelBuffer::clone_from_slice(image.into_rgba8().as_raw(), w, h))
    } else {
        Pixels::Rgb(SharedPixelBuffer::clone_from_slice(image.into_rgb8().as_raw(), w, h))
    }
}

fn io_error(e: std::io::Error) -> DecodeError {
    if e.kind() == std::io::ErrorKind::NotFound {
        DecodeError::NotFound
    } else {
        DecodeError::Failed(e.to_string())
    }
}

fn failed(e: image::ImageError) -> DecodeError {
    DecodeError::Failed(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    const WINDOW: Size = Size { w: 400.0, h: 300.0 };
    const FIT: Target = Target::Fit {
        window: WINDOW,
        scale: 1.0,
    };

    #[test]
    fn opaque_images_are_kept_as_rgb_to_save_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opaque.png");
        RgbImage::from_pixel(10, 10, Rgb([1, 2, 3])).save(&path).unwrap();
        assert!(matches!(decode(&path, Target::Full).unwrap().pixels, Pixels::Rgb(_)));
    }

    #[test]
    fn transparency_survives_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alpha.png");
        RgbaImage::from_pixel(10, 10, Rgba([1, 2, 3, 4])).save(&path).unwrap();
        assert!(matches!(decode(&path, Target::Full).unwrap().pixels, Pixels::Rgba(_)));
    }

    #[test]
    fn fit_target_keeps_only_a_window_sized_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.png");
        RgbImage::new(4000, 3000).save(&path).unwrap();
        let source = decode(&path, FIT).unwrap();
        assert_eq!((source.pixels.width(), source.pixels.height()), (400, 300));
        assert_eq!(source.full, Size { w: 4000.0, h: 3000.0 });
        assert!(!source.is_full_resolution());
    }

    /// Phones store upright photos on their side and say so in EXIF.
    #[test]
    fn photos_taken_upright_are_shown_upright() {
        // Stored 800x400 with a red left half; turned clockwise, red is on top.
        let stored = RgbImage::from_fn(800, 400, |x, _| {
            if x < 400 { Rgb([255, 0, 0]) } else { Rgb([0, 0, 255]) }
        });
        let mut jpeg = std::io::Cursor::new(Vec::new());
        stored.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let mut bytes = jpeg.into_inner();
        let orientation_6 = b"\xff\xe1\0\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        bytes.splice(2..2, orientation_6.iter().copied());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone.jpg");
        std::fs::write(&path, bytes).unwrap();
        for (target, size) in [(FIT, (150, 300)), (Target::Full, (400, 800))] {
            let source = decode(&path, target).unwrap();
            assert_eq!(source.full, Size { w: 400.0, h: 800.0 });
            assert_eq!((source.pixels.width(), source.pixels.height()), size);
            let Pixels::Rgb(pixels) = source.pixels else { unreachable!() };
            let (first, last) = (pixels.as_slice()[0], *pixels.as_slice().last().unwrap());
            assert!(first.r > 200 && last.b > 200, "{first:?} {last:?}");
        }
    }

    #[test]
    fn colour_hidden_under_transparency_stays_hidden_when_shrunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stripes.png");
        RgbaImage::from_fn(1600, 1200, |x, _| {
            if x % 2 == 0 { Rgba([100, 100, 100, 255]) } else { Rgba([255, 0, 0, 0]) }
        })
        .save(&path)
        .unwrap();
        let Pixels::Rgba(pixels) = decode(&path, FIT).unwrap().pixels else { unreachable!() };
        let p = pixels.as_slice()[200];
        assert!((90..=110).contains(&p.r) && (120..=136).contains(&p.a), "{p:?}");
    }

    #[test]
    fn a_header_claiming_billions_of_pixels_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.gif");
        std::fs::write(&path, b"GIF89a\xff\xff\xff\xff\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02L\x01\0;").unwrap();
        let Err(DecodeError::Failed(reason)) = decode(&path, FIT) else { panic!("opened") };
        assert!(reason.contains("65535 × 65535"), "{reason}");
    }

    /// fb20261224a: an SVG with thousands of nested groups closed the app without a message.
    #[test]
    fn fb20261224a_deeply_nested_svg_does_not_crash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested.svg");
        let (open, close) = ("<g>".repeat(20_000), "</g>".repeat(20_000));
        let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9">{open}{close}</svg>"#);
        std::fs::write(&path, svg).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let decoder = crate::worker::spawn(
            "decode",
            |_| 0,
            move |path: PathBuf| {
                tx.send(decode(&path, FIT).map(|_| ())).unwrap();
            },
        );
        decoder.send(path).unwrap();
        assert!(matches!(rx.recv().unwrap(), Err(DecodeError::Failed(_))));
    }

    #[test]
    fn small_images_are_not_resampled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.png");
        RgbImage::new(40, 30).save(&path).unwrap();
        let source = decode(&path, FIT).unwrap();
        assert_eq!((source.pixels.width(), source.pixels.height()), (40, 30));
        assert!(source.is_full_resolution());
    }

    #[test]
    fn content_wins_over_a_wrong_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("really-a-png.jpg");
        RgbImage::new(4, 4).save_with_format(&path, image::ImageFormat::Png).unwrap();
        assert!(decode(&path, Target::Full).is_ok());
    }

    /// fb20261230a: showing an SVG from someone else opened whatever path its `<image>` named.
    #[test]
    fn fb20261230a_an_svg_opens_no_other_file() {
        const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let dir = tempfile::tempdir().unwrap();
        RgbImage::from_pixel(9, 9, Rgb([255, 0, 0])).save(dir.path().join("other.png")).unwrap();
        std::fs::write(dir.path().join("other.svg"), HALF_RED_HALF_BLUE).unwrap();
        let other = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let drawn = |body: &str| {
            let path = dir.path().join("shown.svg");
            let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9">{body}</svg>"#);
            std::fs::write(&path, svg).unwrap();
            let Pixels::Rgba(pixels) = decode(&path, Target::Full).unwrap().pixels else { unreachable!() };
            pixels.as_slice().iter().any(|p| p.a > 0)
        };
        let image = |href: &str| format!(r#"<image width="9" height="9" href="{href}"/>"#);
        let filter = format!(
            r##"<filter id="f"><feImage href="{}"/></filter><rect width="9" height="9" filter="url(#f)"/>"##,
            other("other.png"),
        );
        let opened = [
            ("a PNG", drawn(&image(&other("other.png")))),
            ("an SVG", drawn(&image(&other("other.svg")))),
            ("a PNG by a filter", drawn(&filter)),
        ];
        assert!(opened.iter().all(|(_, was)| !was), "drawn from another file: {opened:?}");
        assert!(drawn(&image(&format!("data:image/png;base64,{DOT}"))), "a picture inside the SVG is gone");
    }

    const HALF_RED_HALF_BLUE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
        <rect width="5" height="10" fill="red"/><rect x="5" width="5" height="10" fill="blue"/></svg>"#;

    #[test]
    fn svg_is_sized_like_a_browser_shows_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        std::fs::write(&path, HALF_RED_HALF_BLUE).unwrap();
        // 10 CSS px on a 2× display are 20 physical pixels.
        let retina = Target::Fit {
            window: WINDOW,
            scale: 2.0,
        };
        let source = decode(&path, retina).unwrap();
        assert_eq!(source.full, Size { w: 20.0, h: 20.0 });
        assert_eq!((source.pixels.width(), source.pixels.height()), (20, 20));
    }

    #[test]
    fn svg_stays_sharp_when_zoomed_far_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        std::fs::write(&path, HALF_RED_HALF_BLUE).unwrap();
        let source = decode(&path, FIT).unwrap();
        // 100× around the red/blue edge at x = 5.
        let region = ImageRect {
            x: 3.0,
            y: 0.0,
            w: 4.0,
            h: 4.0,
        };
        let Pixels::Rgba(out) = rasterize(source.vector.as_ref().unwrap(), region, 400, 400) else {
            unreachable!()
        };
        let row = &out.as_slice()[..400];
        let blended = row.iter().filter(|p| p.r != 0 && p.b != 0).count();
        assert!(blended <= 1, "edge spans {blended} pixels");
        assert_eq!((row[150].r, row[150].b), (255, 0));
        assert_eq!((row[250].r, row[250].b), (0, 255));
    }

    /// A family with Chinese and Latin that usvg's own fallback wouldn't pick for Chinese
    /// next to Arial, so the tests fail without the custom resolver. Taken from the
    /// machine's fonts: which families exist differs, and CI runners have no PingFang.
    fn installed_fallback_family() -> &'static str {
        let mut db = Arc::new(fontdb::Database::new());
        Arc::make_mut(&mut db).load_system_fonts();
        let arial = db.query(&fontdb::Query {
            families: &[fontdb::Family::Name("Arial")],
            ..Default::default()
        });
        let arial = arial.expect("Arial is not installed");
        let default = usvg::FontResolver::default_fallback_selector()('中', &[arial], &mut db)
            .expect("no installed font has Chinese");
        let default_name = &db.face(default).unwrap().families[0].0;
        let family = db
            .faces()
            .filter(|face| !face.families.iter().any(|(name, _)| name == default_name))
            .find(|face| has_char(&db, face.id, '中') && has_char(&db, face.id, 'A'))
            .map(|face| face.families[0].0.clone())
            .expect("the test needs a second font family with Chinese");
        family.leak()
    }

    /// Each glyph's text and whether it was drawn with `family`.
    fn glyphs_in_family(svg: &str, family: &'static str) -> Vec<(String, bool)> {
        let tree = usvg::Tree::from_str(svg, &svg_options(family)).unwrap();
        let db = tree.fontdb();
        let mut glyphs = Vec::new();
        for node in tree.root().children() {
            let usvg::Node::Text(text) = node else { continue };
            for glyph in text.layouted().iter().flat_map(|span| &span.positioned_glyphs) {
                let face = db.face(glyph.font).unwrap();
                let in_family = face.families.iter().any(|(name, _)| name == family);
                glyphs.push((glyph.text.clone(), in_family));
            }
        }
        assert!(!glyphs.is_empty(), "no text was laid out");
        glyphs
    }

    #[test]
    fn text_in_an_uninstalled_font_uses_the_fallback_family() {
        let family = installed_fallback_family();
        let glyphs = glyphs_in_family(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="50">
            <text y="40" font-family="No Such Font" font-size="30">Ab中文</text></svg>"#,
            family,
        );
        assert!(glyphs.iter().all(|(_, in_family)| *in_family), "{family}: {glyphs:?}");
    }

    #[test]
    fn characters_missing_from_an_installed_font_come_from_the_fallback_family() {
        // Arial has no Chinese. usvg reshapes the whole run with the fallback font when
        // that font covers all of it, so only the Chinese is checked.
        let family = installed_fallback_family();
        let glyphs = glyphs_in_family(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="50">
            <text y="40" font-family="Arial" font-size="30">Ab中文</text></svg>"#,
            family,
        );
        let chinese: Vec<_> = glyphs.iter().filter(|(t, _)| !t.is_ascii()).collect();
        assert_eq!(chinese.len(), 2, "{family}: {glyphs:?}");
        assert!(chinese.iter().all(|(_, in_family)| *in_family), "{family}: {glyphs:?}");
    }

    #[test]
    fn missing_file_is_reported_as_not_found() {
        let result = decode(Path::new("/nonexistent/x.jpg"), Target::Full);
        assert!(matches!(result, Err(DecodeError::NotFound)));
    }
}
