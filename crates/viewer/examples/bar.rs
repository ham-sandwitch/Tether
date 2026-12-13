//! Render the screen bar under a sample picture to a PPM file.
use tether_viewer::{bar_buttons, bar_height, draw_bar, Blitter, Canvas};
fn main() {
    let scale = 2.0;
    let (w, h) = (900u32, 560u32);
    let mut img = tether_codec::RgbaImage::new(1600, 1000);
    for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i as u32 % 1600, i as u32 / 1600);
        px.copy_from_slice(&[(60 + x / 16) as u8, (90 + y / 12) as u8, 170, 255]);
    }
    let bar = bar_height(2, scale);
    let mut buf = vec![0u32; (w * h) as usize];
    Blitter::default().blit(&img, &mut buf, w, h - bar);
    let b = bar_buttons(w, h, bar, &[1, 2], scale);
    draw_bar(&mut Canvas { buf: &mut buf, w, h }, bar, &b, 2, Some(1), scale);
    let mut out = format!("P6 {w} {h} 255\n").into_bytes();
    for p in buf {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    std::fs::write(std::env::args().nth(1).unwrap_or("bar.ppm".into()), out).unwrap();
}
