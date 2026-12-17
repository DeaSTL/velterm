//! Image identification by magic bytes plus pixel dimensions from the header alone
//! (PNG IHDR, JPEG SOFn, GIF logical screen descriptor, WebP VP8/VP8L/VP8X). No decoding.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageKind {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub kind: ImageKind,
    pub width: u32,
    pub height: u32,
}

/// Identifies a PNG, JPEG, GIF or WebP image and reads its dimensions. `None` for anything
/// else, including a recognised signature whose header is truncated or reports a zero size.
pub fn sniff(data: &[u8]) -> Option<ImageInfo> {
    let (kind, (width, height)) = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        (ImageKind::Png, png_dims(data)?)
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        (ImageKind::Jpeg, jpeg_dims(data)?)
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        (ImageKind::Gif, gif_dims(data)?)
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        (ImageKind::Webp, webp_dims(data)?)
    } else {
        return None;
    };
    (width > 0 && height > 0).then_some(ImageInfo {
        kind,
        width,
        height,
    })
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn be16(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at + 2)?;
    Some(u32::from(u16::from_be_bytes([b[0], b[1]])))
}

fn le16(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at + 2)?;
    Some(u32::from(u16::from_le_bytes([b[0], b[1]])))
}

fn le24(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at + 3)?;
    Some(u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16))
}

/// Signature, then the first chunk must be IHDR: `[len][IHDR][width BE][height BE]`.
fn png_dims(d: &[u8]) -> Option<(u32, u32)> {
    if d.get(12..16)? != b"IHDR" {
        return None;
    }
    Some((be32(d, 16)?, be32(d, 20)?))
}

/// Walks marker segments to the first start-of-frame (SOF0-3, 5-7, 9-11, 13-15):
/// `[FF Cn][len BE][precision][height BE][width BE]`.
fn jpeg_dims(d: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        if *d.get(i)? != 0xFF {
            return None;
        }
        while *d.get(i)? == 0xFF {
            i += 1;
        }
        let marker = d[i];
        i += 1;
        match marker {
            // Standalone markers carry no length.
            0x01 | 0xD0..=0xD8 => continue,
            // End of image / start of scan before any frame header: not a usable JPEG.
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let len = be16(d, i)? as usize;
        if len < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let height = be16(d, i + 3)?;
            let width = be16(d, i + 5)?;
            return Some((width, height));
        }
        i += len;
    }
}

/// Logical screen descriptor right after the 6-byte signature: width, height as u16 LE.
fn gif_dims(d: &[u8]) -> Option<(u32, u32)> {
    Some((le16(d, 6)?, le16(d, 8)?))
}

/// RIFF container; the first chunk (at 12) decides the layout. Chunk data starts at 20.
fn webp_dims(d: &[u8]) -> Option<(u32, u32)> {
    match d.get(12..16)? {
        b"VP8 " => {
            // Lossy: 3-byte frame tag, start code 9D 01 2A, then 14-bit width/height LE.
            if d.get(23..26)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            Some((le16(d, 26)? & 0x3FFF, le16(d, 28)? & 0x3FFF))
        }
        b"VP8L" => {
            // Lossless: signature 0x2F, then 14 bits width-1 and 14 bits height-1 (LE bits).
            if *d.get(20)? != 0x2F {
                return None;
            }
            let b = d.get(21..25)?;
            let bits = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
        }
        b"VP8X" => {
            // Extended: flags (1), reserved (3), canvas width-1 and height-1 as u24 LE.
            Some((le24(d, 24)? + 1, le24(d, 27)? + 1))
        }
        _ => None,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A minimal PNG header: signature + IHDR for `w`x`h` (no image data needed to sniff).
    pub fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut d = b"\x89PNG\r\n\x1a\n".to_vec();
        d.extend_from_slice(&13u32.to_be_bytes());
        d.extend_from_slice(b"IHDR");
        d.extend_from_slice(&w.to_be_bytes());
        d.extend_from_slice(&h.to_be_bytes());
        d.extend_from_slice(&[8, 6, 0, 0, 0]);
        d.extend_from_slice(&[0, 0, 0, 0]);
        d
    }

    fn jpeg_header(w: u16, h: u16) -> Vec<u8> {
        let mut d = vec![0xFF, 0xD8];
        // APP0 JFIF segment (len 16) before the frame header.
        d.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        d.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        // DHT-like filler segment with a 0xC4 marker, which must not be taken for a SOF.
        d.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x04, 0x00, 0x00]);
        d.extend_from_slice(&[0xFF, 0xC2, 0x00, 0x11, 0x08]);
        d.extend_from_slice(&h.to_be_bytes());
        d.extend_from_slice(&w.to_be_bytes());
        d.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        d
    }

    fn gif_header(w: u16, h: u16) -> Vec<u8> {
        let mut d = b"GIF89a".to_vec();
        d.extend_from_slice(&w.to_le_bytes());
        d.extend_from_slice(&h.to_le_bytes());
        d.extend_from_slice(&[0, 0, 0]);
        d
    }

    fn riff(chunk: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut d = b"RIFF".to_vec();
        d.extend_from_slice(&((4 + 8 + data.len()) as u32).to_le_bytes());
        d.extend_from_slice(b"WEBP");
        d.extend_from_slice(chunk);
        d.extend_from_slice(&(data.len() as u32).to_le_bytes());
        d.extend_from_slice(data);
        d
    }

    #[test]
    fn reads_dimensions_for_every_format() {
        let png = sniff(&png_header(640, 480)).unwrap();
        assert_eq!(
            (png.kind, png.width, png.height),
            (ImageKind::Png, 640, 480)
        );
        assert_eq!(png.kind.mime(), "image/png");

        let jpg = sniff(&jpeg_header(1280, 720)).unwrap();
        assert_eq!(
            (jpg.kind, jpg.width, jpg.height),
            (ImageKind::Jpeg, 1280, 720)
        );
        assert_eq!(jpg.kind.mime(), "image/jpeg");

        let gif = sniff(&gif_header(32, 16)).unwrap();
        assert_eq!((gif.kind, gif.width, gif.height), (ImageKind::Gif, 32, 16));

        // VP8 (lossy): frame tag, start code, 14-bit dims (top bits are scale, masked off).
        let mut vp8 = vec![0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A];
        vp8.extend_from_slice(&(300u16 | 0x4000).to_le_bytes());
        vp8.extend_from_slice(&200u16.to_le_bytes());
        let webp = sniff(&riff(b"VP8 ", &vp8)).unwrap();
        assert_eq!(
            (webp.kind, webp.width, webp.height),
            (ImageKind::Webp, 300, 200)
        );
        assert_eq!(webp.kind.mime(), "image/webp");

        // VP8L (lossless): 0x2F then (w-1) | (h-1) << 14.
        let bits: u32 = (100 - 1) | ((50 - 1) << 14);
        let mut vp8l = vec![0x2F];
        vp8l.extend_from_slice(&bits.to_le_bytes());
        let webp = sniff(&riff(b"VP8L", &vp8l)).unwrap();
        assert_eq!((webp.width, webp.height), (100, 50));

        // VP8X (extended): canvas (w-1, h-1) as u24 LE.
        let mut vp8x = vec![0x10, 0, 0, 0];
        vp8x.extend_from_slice(&[0xFF, 0x0F, 0x00]); // 4095 -> 4096
        vp8x.extend_from_slice(&[0x02, 0x00, 0x00]); // 2 -> 3
        let webp = sniff(&riff(b"VP8X", &vp8x)).unwrap();
        assert_eq!((webp.width, webp.height), (4096, 3));
    }

    #[test]
    fn rejects_truncated_zero_sized_and_non_image_data() {
        let png = png_header(10, 10);
        for cut in [8, 15, 20, 23] {
            assert!(sniff(&png[..cut]).is_none(), "png cut at {cut}");
        }
        assert!(sniff(&png_header(0, 10)).is_none());

        let jpg = jpeg_header(10, 10);
        for cut in [3, 10, 24, 30] {
            assert!(sniff(&jpg[..cut]).is_none(), "jpeg cut at {cut}");
        }
        // Start of scan before any frame header.
        assert!(sniff(&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02]).is_none());

        assert!(sniff(&gif_header(5, 5)[..8]).is_none());
        assert!(sniff(b"RIFF\0\0\0\0WEBPVP8 ").is_none());
        assert!(sniff(b"RIFF\0\0\0\0WAVEfmt ").is_none());

        assert!(sniff(b"").is_none());
        assert!(sniff(b"not an image at all, just text").is_none());
        assert!(sniff(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_none());
    }
}
