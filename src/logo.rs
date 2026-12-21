//! Le logo de Mixeur, dessiné en code : un carré arrondi de la couleur d'accent avec trois
//! faders blancs. Aucun fichier image à embarquer.
//!
//! Ce fichier n'utilise rien d'autre que `std` : le script de compilation (`build.rs`)
//! l'inclut aussi tel quel pour fabriquer l'icône `.ico` de l'exécutable.

/// Le logo en RGBA (sur-échantillonné 4×4 pour des bords lisses).
pub fn logo_rgba(size: u32, color: [u8; 3]) -> Vec<u8> {
    let n = size as f32;
    let accent = [color[0] as f32, color[1] as f32, color[2] as f32];
    let mut out = vec![0u8; (size * size * 4) as usize];
    // Coordonnées normalisées 0..1.
    let rounded = |x: f32, y: f32| {
        let r = 0.22;
        let dx = (x - 0.5).abs() - (0.5 - r);
        let dy = (y - 0.5).abs() - (0.5 - r);
        let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
        outside <= r && x >= 0.0 && x <= 1.0 && y >= 0.0 && y <= 1.0
    };
    let faders = [(0.29f32, 0.36f32), (0.5, 0.64), (0.71, 0.44)];
    let white = |x: f32, y: f32| -> f32 {
        let mut a: f32 = 0.0;
        for (fx, ky) in faders {
            // Rail fin.
            if (x - fx).abs() < 0.035 && (0.2..=0.8).contains(&y) {
                a = a.max(0.55);
            }
            // Bouton du fader.
            if ((x - fx).powi(2) + (y - ky).powi(2)).sqrt() < 0.095 {
                a = 1.0;
            }
        }
        a
    };
    const SS: u32 = 4;
    for py in 0..size {
        for px in 0..size {
            let (mut cov, mut wsum) = (0.0f32, 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / n;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / n;
                    if rounded(x, y) {
                        cov += 1.0;
                        wsum += white(x, y);
                    }
                }
            }
            let total = (SS * SS) as f32;
            let alpha = cov / total;
            if alpha == 0.0 {
                continue;
            }
            let w = wsum / cov;
            let i = ((py * size + px) * 4) as usize;
            for c in 0..3 {
                out[i + c] = (accent[c] * (1.0 - w) + 255.0 * w).round() as u8;
            }
            out[i + 3] = (alpha * 255.0).round() as u8;
        }
    }
    out
}

/// Un fichier `.ico` multi-tailles (images 32 bits BMP), pour l'icône de l'exécutable.
#[allow(dead_code)]
pub fn ico_bytes(sizes: &[u32], color: [u8; 3]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let rgba = logo_rgba(s, color);
            let mask_row = s.div_ceil(32) * 4;
            let mut img = Vec::new();
            // BITMAPINFOHEADER (hauteur doublée : image + masque).
            for v in [40u32, s, s * 2] {
                img.extend_from_slice(&v.to_le_bytes());
            }
            img.extend_from_slice(&1u16.to_le_bytes());
            img.extend_from_slice(&32u16.to_le_bytes());
            for v in [0u32, s * s * 4 + mask_row * s, 0, 0, 0, 0] {
                img.extend_from_slice(&v.to_le_bytes());
            }
            // Pixels BGRA, de bas en haut.
            for y in (0..s).rev() {
                for x in 0..s {
                    let i = ((y * s + x) * 4) as usize;
                    img.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
                }
            }
            img.extend(std::iter::repeat_n(0u8, (mask_row * s) as usize));
            img
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, img) in sizes.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        out.extend(img);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_has_transparent_corners_and_colored_body() {
        let s = 32;
        let px = logo_rgba(s, [0xff, 0x6a, 0x3d]);
        assert_eq!(px[3], 0, "coin opaque");
        let center = ((s / 2 * s + 4) * 4) as usize; // bord gauche, au milieu : la couleur
        assert_eq!(px[center + 3], 255);
        assert!(px[center] > 200 && px[center + 2] < 120);
    }

    #[test]
    fn ico_header_is_valid() {
        let ico = ico_bytes(&[16, 256], [10, 20, 30]);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);
        assert_eq!(ico[6], 16);
        assert_eq!(ico[22], 0); // 256 s'écrit 0
    }
}
