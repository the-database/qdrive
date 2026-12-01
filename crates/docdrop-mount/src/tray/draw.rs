//! docdrop's icon, drawn in code at any size: a tablet, gray when nothing is mounted and blue
//! with a drop arrow when a device is. Shapes are laid out on a 32-unit grid.
//!
//! Used by the tray, and by `examples/make-icon.rs` to write `assets/docdrop.ico`.

/// Samples per pixel side, for smooth edges.
const SS: usize = 4;

type Rgba = [u8; 4];

/// Rounded rectangle from (x0, y0) to (x1, y1) with corner radius r.
fn in_rrect(x: f32, y: f32, (x0, y0, x1, y1): (f32, f32, f32, f32), r: f32) -> bool {
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    let (dx, dy) = (x - cx, y - cy);
    x >= x0 && x <= x1 && y >= y0 && y <= y1 && dx * dx + dy * dy <= r * r
}

fn in_tri(x: f32, y: f32, [a, b, c]: [(f32, f32); 3]) -> bool {
    let s = |p: (f32, f32), q: (f32, f32)| (x - q.0) * (p.1 - q.1) - (p.0 - q.0) * (y - q.1);
    let (d1, d2, d3) = (s(a, b), s(b, c), s(c, a));
    let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(neg && pos)
}

/// The icon's RGBA pixels, `n`×`n`.
pub fn pixels(n: usize, active: bool) -> Vec<u8> {
    let body: Rgba = if active { [0x25, 0x63, 0xeb, 255] } else { [0x6b, 0x72, 0x80, 255] };
    let screen: Rgba = if active { [0xef, 0xf6, 0xff, 255] } else { [0xe5, 0xe7, 0xeb, 255] };
    let mut out = vec![0u8; n * n * 4];
    for py in 0..n {
        for px in 0..n {
            let mut acc = [0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let k = 32.0 / n as f32;
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) * k;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) * k;
                    let mut c: Option<Rgba> = None;
                    if in_rrect(x, y, (6.0, 1.5, 26.0, 30.5), 4.0) {
                        c = Some(body);
                    }
                    if in_rrect(x, y, (8.5, 4.0, 23.5, 25.5), 1.5) {
                        c = Some(screen);
                    }
                    let dot = (x - 16.0).powi(2) + (y - 28.0).powi(2) <= 1.3f32.powi(2);
                    if dot {
                        c = Some(screen);
                    }
                    if active
                        && (in_rrect(x, y, (14.2, 7.0, 17.8, 15.5), 0.5)
                            || in_tri(x, y, [(10.5, 14.5), (21.5, 14.5), (16.0, 21.5)]))
                    {
                        c = Some(body);
                    }
                    if let Some(c) = c {
                        // Premultiplied, so edges blend into transparency cleanly.
                        let a = c[3] as f32 / 255.0;
                        for k in 0..3 {
                            acc[k] += c[k] as f32 * a;
                        }
                        acc[3] += a;
                    }
                }
            }
            let samples = (SS * SS) as f32;
            let a = acc[3] / samples;
            let i = (py * n + px) * 4;
            if a > 0.0 {
                for k in 0..3 {
                    out[i + k] = (acc[k] / samples / a).round().clamp(0.0, 255.0) as u8;
                }
                out[i + 3] = (a * 255.0).round() as u8;
            }
        }
    }
    out
}
