//! App pictures: fetched once, kept on disk, and drawn at exactly the size they're shown.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::imageops::{FilterType, overlay, resize};
use image::{ImageReader, Limits, Rgba, RgbaImage};
use md5::Md5;
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};
use crate::net;
use crate::paths::{CACHE_DIR, write_atomic};
use crate::view::Pic;
use crate::win::hex;

const MAX_FILE: u64 = 8 << 20;

/// Box in real pixels; `round` = corner radius (0 = a screenshot: no square, no background).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fit {
    pub w: u32,
    pub h: u32,
    pub round: u32,
}

/// Straight RGBA, 4 bytes a pixel.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

fn sized(url: &str, fit: Fit) -> String {
    let size = if fit.round > 0 { "w=192&h=192" } else { "w=720" };
    format!("{url}{}{size}", if url.contains('?') { '&' } else { '?' })
}

/// Icons keep the name the Python version gave them, so its cache carries over.
fn cache_file(url: &str, fit: Fit) -> PathBuf {
    let key = if fit.round > 0 { url.to_string() } else { format!("{url}|720") };
    CACHE_DIR.join("img").join(format!("{}.img", hex(&Sha1::digest(key))))
}

/// From the disk cache, else from Microsoft, else the installed app's own logo. Slow: not for the window's thread.
pub fn load(p: &Pic, fit: Fit, dark: bool) -> Result<Pixels> {
    if let Some(url) = p.url.as_deref().filter(|u| u.starts_with("https://")) {
        let f = cache_file(url, fit);
        if let Some(px) = std::fs::read(&f).ok().and_then(|b| draw(&b, p.tint.as_deref(), fit).ok()) {
            return Ok(px);
        }
        let got = net::get_bytes(&sized(url, fit), MAX_FILE).and_then(|b| {
            let px = draw(&b, p.tint.as_deref(), fit)?;
            let _ = std::fs::create_dir_all(CACHE_DIR.join("img"));
            let _ = write_atomic(&f, &b);
            Ok(px)
        });
        if got.is_ok() || p.file.is_none() {
            return got;
        }
    }
    let f: &Path = p.file.as_deref().ok_or_else(|| Error::msg("no picture"))?;
    draw(&std::fs::read(f)?, Some(if dark { "#3a3a3a" } else { "#e6e6e6" }), fit)
}

fn draw(bytes: &[u8], tint: Option<&str>, fit: Fit) -> Result<Pixels> {
    let bad = |e: image::ImageError| Error::msg(format!("unreadable picture: {e}"));
    let mut r = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height, limits.max_alloc) = (Some(8192), Some(8192), Some(128 << 20));
    r.limits(limits);
    let img = r.decode().map_err(bad)?.into_rgba8();
    let (w, h) = (img.width().max(1), img.height().max(1));
    let k = (f64::from(fit.w) / f64::from(w)).min(f64::from(fit.h) / f64::from(h));
    let to = |v: u32, max: u32| ((f64::from(v) * k).round() as u32).clamp(1, max.max(1));
    let small = resize(&img, to(w, fit.w), to(h, fit.h), FilterType::Triangle);
    let out = if fit.round == 0 {
        small
    } else {
        let back = tint.and_then(colour).map_or(Rgba([0; 4]), |(r, g, b)| Rgba([r, g, b, 255]));
        let mut sq = RgbaImage::from_pixel(fit.w, fit.h, back);
        overlay(&mut sq, &small, i64::from((fit.w - small.width()) / 2), i64::from((fit.h - small.height()) / 2));
        round_corners(&mut sq, fit.round);
        sq
    };
    Ok(Pixels { w: out.width(), h: out.height(), rgba: out.into_raw() })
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

    const ICON: Fit = Fit { w: 40, h: 40, round: 6 };

    fn png(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        RgbaImage::from_pixel(w, h, Rgba(c)).write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn at(p: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * p.w + x) * 4) as usize;
        p.rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn icons_are_square_tinted_and_rounded() {
        let p = draw(&png(100, 50, [255, 0, 0, 255]), Some("#0000ff"), ICON).unwrap();
        assert_eq!((p.w, p.h, p.rgba.len()), (40, 40, 6400));
        assert_eq!((at(&p, 20, 20), at(&p, 20, 2)), ([255, 0, 0, 255], [0, 0, 255, 255]));
        assert_eq!((at(&p, 0, 0)[3], at(&p, 39, 39)[3], at(&p, 0, 20)[3]), (0, 0, 255));
    }

    #[test]
    fn screenshots_keep_their_shape() {
        let p = draw(&png(200, 100, [1, 2, 3, 255]), None, Fit { w: 360, h: 210, round: 0 }).unwrap();
        assert_eq!((p.w, p.h, at(&p, 0, 0)), (360, 180, [1, 2, 3, 255]));
        let tall = draw(&png(1, 4000, [1, 2, 3, 255]), None, Fit { w: 360, h: 210, round: 0 }).unwrap();
        assert_eq!((tall.w, tall.h), (1, 210));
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
        let shot = Fit { round: 0, ..ICON };
        assert_eq!(sized("https://a/b", ICON), "https://a/b?w=192&h=192");
        assert_eq!(sized("https://a/b?c=1", shot), "https://a/b?c=1&w=720");
        assert_ne!(cache_file("https://a/b", ICON), cache_file("https://a/b", shot));
    }
}
