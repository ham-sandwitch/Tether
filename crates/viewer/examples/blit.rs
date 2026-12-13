//! Time drawing a remote frame into the window buffer.
use std::time::Instant;
use tether_viewer::{place_actual, Blitter};
fn main() {
    let img = tether_codec::RgbaImage::new(2940, 1912);
    let mut b = Blitter::default();
    for (win_w, win_h, actual) in [(1600u32, 1040u32, false), (1920, 1080, true), (2940, 1912, false)] {
        let mut buf = vec![0u32; (win_w * win_h) as usize];
        b.blit(&img, &mut buf, win_w, win_h);
        let t = Instant::now();
        for _ in 0..20 {
            if actual {
                b.draw(&img, &mut buf, win_w, place_actual(img.width, img.height, win_w, win_h, (0.0, 0.0)));
            } else {
                b.blit(&img, &mut buf, win_w, win_h);
            }
        }
        println!("{win_w}x{win_h} actual={actual}: {:.1} ms", t.elapsed().as_secs_f64() * 50.0);
    }
}
