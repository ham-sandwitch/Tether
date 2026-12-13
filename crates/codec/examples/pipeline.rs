//! Time each stage of the screen-sharing pipeline at a given size:
//! `cargo run --release -p tether-codec --example pipeline -- 2940 1912`
use std::time::{Duration, Instant};
use tether_codec::*;

fn screen(w: u32, h: u32, t: u32) -> RgbaImage {
    // A light desktop with text-like strokes and a window being dragged.
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let yy = y + t * 3;
            let text = (yy % 22) < 14 && ((x * 7 + yy * 3) % 9) < 2 && ((x / 9 + yy / 22) % 5 != 0);
            let win = (200 + t * 12..900 + t * 12).contains(&x) && (300..800).contains(&y);
            let v = if text { 40 } else if win { 200 } else { 245 };
            img.data[i..i + 4].copy_from_slice(&[v, v, if win { 255 } else { v }, 255]);
        }
    }
    img
}

fn main() {
    let a: Vec<u32> = std::env::args().skip(1).filter_map(|s| s.parse().ok()).collect();
    let (w, h) = (*a.first().unwrap_or(&2940) & !1, *a.get(1).unwrap_or(&1912) & !1);
    let frames: Vec<RgbaImage> = (0..30).map(|t| screen(w, h, t)).collect();
    let kbps: u32 = std::env::var("KBPS").ok().and_then(|v| v.parse().ok()).unwrap_or(25_000);
    let single = std::env::var("SINGLE").is_ok();
    let mut enc: Box<dyn VideoEncoder> = if single {
        Box::new(H264Encoder::new(w, h, 30, kbps * 1000).unwrap())
    } else {
        let e = StripedEncoder::new(w, h, 30, kbps * 1000).unwrap();
        println!("{} stripes, {} encoder (TETHER_SOFTWARE_VIDEO=1 forces software)", e.stripe_count(), if e.is_hardware() { "hardware" } else { "software" });
        Box::new(e)
    };
    let mut dec: Box<dyn VideoDecoder> = if single { Box::new(H264Decoder::new().unwrap()) } else { Box::new(StripedDecoder::new().unwrap()) };
    let (mut te, mut td, mut bytes) = (Duration::ZERO, Duration::ZERO, 0usize);
    let mut n = 0;
    let mut q = 0.0;
    let start = Instant::now();
    for (i, f) in frames.iter().cycle().take(60).enumerate() {
        // Real time at 30 fps, as on a screen (late frames don't wait).
        let due = start + Duration::from_millis(i as u64 * 1000 / 30);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let t = Instant::now();
        let Some(out) = enc.encode(f).unwrap() else { continue };
        te += t.elapsed();
        bytes += out.data.len();
        let t = Instant::now();
        let img = dec.decode(&out.data).unwrap();
        td += t.elapsed();
        n += 1;
        if let Some(img) = img {
            q += psnr(&img, f);
        }
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.0 / n as f64;
    let secs = start.elapsed().as_secs_f64();
    println!("{:.1} Mbit/s sent", bytes as f64 * 8.0 / secs / 1e6);
    println!("{w}x{h}: encode {:.1} ms, decode {:.1} ms per frame, {:.0} kB/frame, {:.1} dB ({n} frames)", ms(te), ms(td), bytes as f64 / n as f64 / 1000.0, q / n as f64);
}
