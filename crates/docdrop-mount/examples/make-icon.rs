//! Writes `assets/docdrop.ico` from the icon drawing in `src/tray/draw.rs`: the exe's icon (and
//! the installer's and the drive's), in the sizes Windows asks for.
//!
//!   cargo run -p docdrop-mount --example make-icon

#[path = "../src/tray/draw.rs"]
mod draw;

const SIZES: [usize; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

/// One icon image as a 32-bit DIB: header, bottom-up BGRA rows, then an all-clear AND mask.
fn dib(n: usize, rgba: &[u8]) -> Vec<u8> {
    let mask_row = n.div_ceil(32) * 4;
    let mut out = Vec::new();
    let u32le = |v: u32, o: &mut Vec<u8>| o.extend_from_slice(&v.to_le_bytes());
    u32le(40, &mut out);
    u32le(n as u32, &mut out);
    u32le(2 * n as u32, &mut out); // color + mask
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    u32le(0, &mut out);
    u32le((n * n * 4 + mask_row * n) as u32, &mut out);
    for _ in 0..4 {
        u32le(0, &mut out);
    }
    for y in (0..n).rev() {
        for x in 0..n {
            let p = &rgba[(y * n + x) * 4..][..4];
            out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    out.resize(out.len() + mask_row * n, 0);
    out
}

fn main() {
    let images: Vec<(usize, Vec<u8>)> = SIZES.iter().map(|&n| (n, dib(n, &draw::pixels(n, true)))).collect();
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (n, data) in &images {
        let side = if *n >= 256 { 0 } else { *n as u8 };
        ico.extend_from_slice(&[side, side, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in &images {
        ico.extend_from_slice(data);
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("docdrop.ico");
    std::fs::write(&path, ico).expect("couldn't write the icon");
    println!("wrote {}", path.display());
}
