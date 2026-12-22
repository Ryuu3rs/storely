//! App pictures: fetched once, kept on disk, and drawn at exactly the size they're shown.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use image::imageops::{FilterType, crop_imm, overlay, resize};
use image::{DynamicImage, ImageReader, Limits, Rgba, RgbImage, RgbaImage};
use md5::Md5;
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};
use crate::net;
use crate::paths::{CACHE_DIR, write_atomic};
use crate::view::Pic;
use crate::win::hex;

const MAX_FILE: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Style {
    /// a square with the app's colour behind it
    Icon,
    /// the whole picture
    Shot,
    /// fills the box, and fades out to the left and bottom so text can sit next to it
    Art,
}

/// Box in real pixels; `round` = corner radius.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fit {
    pub w: u32,
    pub h: u32,
    pub round: u32,
    pub style: Style,
}

/// Ready to put on screen with as little work as possible each time.
pub enum Pixels {
    /// just copied
    Solid(RgbImage),
    /// colours already multiplied by their alpha
    Clear(RgbaImage),
}

/// Theme.surface in main.slint: what is around the rounded corners of a screenshot.
const SURFACE: [[u8; 3]; 2] = [[0xf9; 3], [0x27; 3]];

fn finish(mut img: RgbaImage, fit: Fit, dark: bool) -> Pixels {
    let part = |c: u8, a: u8| (u16::from(c) * u16::from(a) / 255) as u8;
    if fit.style == Style::Shot {
        let back = SURFACE[usize::from(dark)];
        return Pixels::Solid(RgbImage::from_fn(img.width(), img.height(), |x, y| {
            let [r, g, b, a] = img.get_pixel(x, y).0;
            let on = |c: u8, k: usize| part(c, a) + part(back[k], 255 - a);
            image::Rgb([on(r, 0), on(g, 1), on(b, 2)])
        }));
    }
    for p in img.pixels_mut() {
        let [r, g, b, a] = p.0;
        p.0 = [part(r, a), part(g, a), part(b, a), a];
    }
    Pixels::Clear(img)
}

/// The width to ask Microsoft for.
fn fetch_width(fit: Fit) -> u32 {
    match fit.style {
        Style::Icon => 192,
        Style::Shot if fit.w.max(fit.h) <= 720 => 720,
        Style::Shot | Style::Art => 1280,
    }
}

fn sized(url: &str, fit: Fit) -> String {
    let (w, sep) = (fetch_width(fit), if url.contains('?') { '&' } else { '?' });
    if fit.style == Style::Icon { format!("{url}{sep}w={w}&h={w}") } else { format!("{url}{sep}w={w}") }
}

fn file_for(key: &str) -> PathBuf {
    CACHE_DIR.join("img").join(format!("{}.img", hex(&Sha1::digest(key))))
}

/// Icons keep the name the Python version gave them, so its cache carries over.
fn cache_file(url: &str, fit: Fit) -> PathBuf {
    if fit.style == Style::Icon { file_for(url) } else { file_for(&format!("{url}|{}", fetch_width(fit))) }
}

fn keep(f: &Path, bytes: &[u8]) {
    let _ = std::fs::create_dir_all(CACHE_DIR.join("img"));
    let _ = write_atomic(f, bytes);
}

/// Being downloaded for the viewer right now, so nobody fetches the same picture twice.
static FETCHING: (Mutex<BTreeSet<String>>, Condvar) = (Mutex::new(BTreeSet::new()), Condvar::new());

struct Fetching<'a>(&'a str);

impl Fetching<'_> {
    fn start(key: &str) -> Fetching<'_> {
        let mut now = FETCHING.0.lock().unwrap_or_else(|e| e.into_inner());
        while now.contains(key) {
            now = FETCHING.1.wait(now).unwrap_or_else(|e| e.into_inner());
        }
        now.insert(key.into());
        Fetching(key)
    }
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        FETCHING.0.lock().unwrap_or_else(|e| e.into_inner()).remove(self.0);
        FETCHING.1.notify_all();
    }
}

/// How wide the viewer's copy is: as published, but no more than anyone can see.
fn big_width(published: u32) -> u32 {
    if published == 0 { 1920 } else { published.min(2560) }
}

fn big_bytes(url: &str, published: u32) -> Result<Vec<u8>> {
    if !url.starts_with("https://") {
        return Err(Error::msg("no picture"));
    }
    let w = big_width(published);
    let key = format!("{url}|big{w}");
    let _one = Fetching::start(&key);
    let f = file_for(&key);
    if let Ok(b) = std::fs::read(&f) {
        return Ok(b);
    }
    let b = net::get_bytes(&format!("{url}{}w={w}", if url.contains('?') { '&' } else { '?' }), 4 * MAX_FILE)?;
    decode(&b)?;
    keep(&f, &b);
    Ok(b)
}

/// A screenshot for the viewer. Slow: not for the window's thread.
pub fn big(url: &str, published: u32) -> Result<RgbImage> {
    Ok(decode(&big_bytes(url, published)?)?.into_rgb8())
}

/// Have it on disk for when it's wanted.
pub fn fetch_big(url: &str, published: u32) {
    let _ = big_bytes(url, published);
}

/// Larger than this, the window stretches what it has: a sharper copy would cost a lot of memory and show no more.
const SHARPEST: u32 = 2880;

pub fn at_size(img: &RgbImage, w: u32, h: u32) -> RgbImage {
    let k = (f64::from(SHARPEST) / f64::from(w.max(h).max(1))).min(1.0);
    let to = |v: u32| ((f64::from(v) * k).round() as u32).max(1);
    resize(img, to(w), to(h), FilterType::Triangle)
}

/// From the disk cache, else from Microsoft, else the installed app's own logo. Slow: not for the window's thread.
pub fn load(p: &Pic, fit: Fit, dark: bool) -> Result<Pixels> {
    if let Some(url) = p.url.as_deref().filter(|u| u.starts_with("https://")) {
        let f = cache_file(url, fit);
        if let Some(px) = std::fs::read(&f).ok().and_then(|b| draw(&b, p.tint.as_deref(), fit).ok()) {
            return Ok(finish(px, fit, dark));
        }
        let got = net::get_bytes(&sized(url, fit), MAX_FILE).and_then(|b| {
            let px = draw(&b, p.tint.as_deref(), fit)?;
            keep(&f, &b);
            Ok(finish(px, fit, dark))
        });
        if got.is_ok() || p.file.is_none() {
            return got;
        }
    }
    let f: &Path = p.file.as_deref().ok_or_else(|| Error::msg("no picture"))?;
    Ok(finish(draw(&std::fs::read(f)?, Some(if dark { "#3a3a3a" } else { "#e6e6e6" }), fit)?, fit, dark))
}

fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let mut r = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height, limits.max_alloc) = (Some(8192), Some(8192), Some(128 << 20));
    r.limits(limits);
    r.decode().map_err(|e| Error::msg(format!("unreadable picture: {e}")))
}

fn draw(bytes: &[u8], tint: Option<&str>, fit: Fit) -> Result<RgbaImage> {
    let img = decode(bytes)?.into_rgba8();
    let (w, h) = (f64::from(img.width().max(1)), f64::from(img.height().max(1)));
    let (across, down) = (f64::from(fit.w) / w, f64::from(fit.h) / h);
    let to = |v: f64, k: f64, max: u32| ((v * k).round() as u32).clamp(1, max.max(1));
    let k = across.min(down);
    let (sw, sh) = (to(w, k, fit.w), to(h, k, fit.h));
    let mut out = match fit.style {
        Style::Icon => {
            let small = resize(&img, sw, sh, FilterType::Triangle);
            let back = tint.and_then(colour).map_or(Rgba([0; 4]), |(r, g, b)| Rgba([r, g, b, 255]));
            let mut sq = RgbaImage::from_pixel(fit.w, fit.h, back);
            overlay(&mut sq, &small, i64::from((fit.w - sw) / 2), i64::from((fit.h - sh) / 2));
            sq
        }
        // the box was made for this shape: a rounding difference must not leave an edge
        Style::Shot if fit.w - sw <= 2 && fit.h - sh <= 2 => resize(&img, fit.w, fit.h, FilterType::Triangle),
        Style::Shot => {
            let small = resize(&img, sw, sh, FilterType::Triangle);
            let mut all = RgbaImage::new(fit.w, fit.h);
            overlay(&mut all, &small, i64::from((fit.w - sw) / 2), i64::from((fit.h - sh) / 2));
            all
        }
        Style::Art => {
            let k = across.max(down);
            let (cw, ch) = (to(f64::from(fit.w), 1.0 / k, img.width()), to(f64::from(fit.h), 1.0 / k, img.height()));
            let part = crop_imm(&img, (img.width() - cw) / 2, (img.height() - ch) / 2, cw, ch).to_image();
            let mut art = resize(&part, fit.w, fit.h, FilterType::Triangle);
            fade(&mut art);
            art
        }
    };
    if fit.round > 0 {
        round_corners(&mut out, fit.round);
    }
    Ok(out)
}

/// Nothing at the left edge, everything from halfway; and a little less towards the bottom.
fn fade(img: &mut RgbaImage) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let soft = |t: f32| { let t = t.clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
    for (x, y, p) in img.enumerate_pixels_mut() {
        let across = soft(x as f32 / (w * 0.55));
        let down = 0.45 + 0.55 * soft((h - y as f32) / (h * 0.4));
        p.0[3] = (f32::from(p.0[3]) * across * down).round() as u8;
    }
}

fn round_corners(img: &mut RgbaImage, radius: u32) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let r = (radius as f32).min(w / 2.0).min(h / 2.0);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
        let (dx, dy) = ((r - x).max(x - (w - r)).max(0.0), (r - y).max(y - (h - r)).max(0.0));
        let cover = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
        p.0[3] = (f32::from(p.0[3]) * cover).round() as u8;
    }
}

/// "#rrggbb" only; Microsoft also sends "transparent" and names.
fn colour(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii())?;
    let part = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some((part(0)?, part(2)?, part(4)?))
}

/// The letter and its colour, for an app without a picture (yet).
pub fn letter(title: &str) -> (String, (u8, u8, u8)) {
    let hue = f32::from(<Md5 as md5::Digest>::digest(title.as_bytes())[0]) / 256.0 * 6.0;
    // hsl(hue, 35%, 27%), as in the Python version
    let (l, s) = (70.0 / 255.0, 90.0 / 255.0);
    let c = (1.0 - (2.0 * l - 1.0f32).abs()) * s;
    let x = c * (1.0 - (hue % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let to = |v: f32| ((v + l - c / 2.0) * 255.0).round() as u8;
    let first = title.chars().next().map_or("?".into(), |c| c.to_uppercase().to_string());
    (first, (to(r), to(g), to(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICON: Fit = Fit { w: 40, h: 40, round: 6, style: Style::Icon };
    const SHOT: Fit = Fit { w: 360, h: 210, round: 0, style: Style::Shot };

    fn png(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        RgbaImage::from_pixel(w, h, Rgba(c)).write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn at(p: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        p.get_pixel(x, y).0
    }

    #[test]
    fn icons_are_square_tinted_and_rounded() {
        let p = draw(&png(100, 50, [255, 0, 0, 255]), Some("#0000ff"), ICON).unwrap();
        assert_eq!(p.dimensions(), (40, 40));
        assert_eq!((at(&p, 20, 20), at(&p, 20, 2)), ([255, 0, 0, 255], [0, 0, 255, 255]));
        assert_eq!((at(&p, 0, 0)[3], at(&p, 39, 39)[3], at(&p, 0, 20)[3]), (0, 0, 255));
    }

    #[test]
    fn screenshots_keep_their_shape() {
        let p = draw(&png(200, 100, [1, 2, 3, 255]), None, SHOT).unwrap();
        assert_eq!(p.dimensions(), (360, 210));
        assert_eq!((at(&p, 180, 14)[3], at(&p, 180, 15), at(&p, 180, 194), at(&p, 180, 195)[3]), (0, [1, 2, 3, 255], [1, 2, 3, 255], 0));
        let same = draw(&png(1920, 1079, [1, 2, 3, 255]), None, Fit { w: 533, h: 300, ..SHOT }).unwrap();
        assert!(same.pixels().all(|p| p.0 == [1, 2, 3, 255]), "no edge left over");
    }

    #[test]
    fn artwork_fills_its_box_and_fades() {
        let p = draw(&png(1000, 1000, [200, 100, 50, 255]), None, Fit { w: 160, h: 90, round: 0, style: Style::Art }).unwrap();
        assert_eq!((p.dimensions(), at(&p, 0, 10)[3], at(&p, 159, 0)), ((160, 90), 0, [200, 100, 50, 255]));
        let row: Vec<u8> = (0..160).map(|x| at(&p, x, 10)[3]).collect();
        assert!(row.is_sorted() && at(&p, 159, 89)[3] < 130);
    }

    #[test]
    fn pictures_are_ready_to_draw() {
        let one = |c| RgbaImage::from_pixel(1, 1, Rgba(c));
        let Pixels::Solid(p) = finish(one([200, 100, 0, 0]), SHOT, true) else { panic!("screenshots are solid") };
        assert_eq!(p.get_pixel(0, 0).0, SURFACE[1], "corners show the page");
        let Pixels::Solid(p) = finish(one([200, 100, 0, 255]), SHOT, false) else { panic!() };
        assert_eq!(p.get_pixel(0, 0).0, [200, 100, 0]);
        let Pixels::Clear(p) = finish(one([200, 100, 0, 51]), ICON, true) else { panic!("icons have corners") };
        assert_eq!(p.get_pixel(0, 0).0, [40, 20, 0, 51]);
        let ui = include_str!("../ui/main.slint");
        assert!(ui.contains("surface: dark ? #272727 : #f9f9f9;"), "SURFACE must match the theme");
    }

    #[test]
    fn the_viewer_never_asks_for_more_than_there_is() {
        assert_eq!((big_width(0), big_width(800), big_width(3840)), (1920, 800, 2560));
        let img = RgbImage::from_pixel(64, 32, image::Rgb([9, 8, 7]));
        assert_eq!(at_size(&img, 128, 64).dimensions(), (128, 64));
        assert_eq!(at_size(&img, 10_000, 5_000).dimensions(), (2880, 1440));
        assert!(big("http://example.com/x.png", 100).is_err());
    }

    #[test]
    fn rubbish_is_an_error_not_a_crash() {
        assert!(draw(b"", None, ICON).is_err() && draw(b"<html>", None, ICON).is_err());
        let mut cut = png(64, 64, [9, 9, 9, 255]);
        cut.truncate(60);
        assert!(draw(&cut, None, ICON).is_err());
        let mut huge = png(8, 8, [0; 4]);
        huge[16..24].copy_from_slice(&[0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff]); // claims 65535 x 65535
        assert!(draw(&huge, None, ICON).is_err());
    }

    #[test]
    fn colours_and_letters() {
        assert_eq!((colour("#0a0B0c"), colour("transparent"), colour("#12"), colour("#\u{e9}\u{e9}\u{e9}")), (Some((10, 11, 12)), None, None, None));
        assert_eq!((letter("paint").0.as_str(), letter("").0.as_str(), letter("\u{e9}t\u{e9}").0.as_str()), ("P", "?", "\u{c9}"));
        assert_eq!(letter("Paint"), letter("Paint"));
    }

    #[test]
    fn only_secure_addresses_are_fetched() {
        let p = Pic { url: Some("http://example.com/x.png".into()), ..Default::default() };
        assert!(load(&p, ICON, true).err().unwrap().to_string().contains("no picture"));
    }

    #[test]
    fn addresses_ask_for_the_right_size() {
        assert_eq!(sized("https://a/b", ICON), "https://a/b?w=192&h=192");
        assert_eq!(sized("https://a/b?c=1", SHOT), "https://a/b?c=1&w=720");
        assert_eq!(sized("https://a/b", Fit { w: 1066, h: 600, ..SHOT }), "https://a/b?w=1280");
        assert_ne!(cache_file("https://a/b", ICON), cache_file("https://a/b", SHOT));
    }
}
