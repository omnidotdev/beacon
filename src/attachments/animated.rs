//! Animated image detection
//!
//! See Less checks the first frame of an image only, so an animated GIF, PNG
//! (APNG), or WebP could show a model frames that were never screened. The
//! gateway has no image decoder to send just the screened frame, so it
//! refuses animated images instead. Detection reads the bytes, never the
//! label, and anything it cannot read counts as animated (fail closed)

/// Whether `bytes` hold an image with more than one frame
pub fn is_animated(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"GIF8") {
        return gif_frames(bytes).is_none_or(|frames| frames > 1);
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return png_animated(bytes);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return webp_animated(bytes);
    }
    false
}

/// How many frames a GIF holds, `None` when its blocks cannot be read
fn gif_frames(bytes: &[u8]) -> Option<usize> {
    // Header (6) and logical screen descriptor (7)
    let flags = *bytes.get(10)?;
    let mut at = 13;
    if flags & 0x80 != 0 {
        at += 3 << ((flags & 0x07) + 1);
    }

    let mut frames = 0;
    loop {
        match *bytes.get(at)? {
            // Trailer
            0x3b => return Some(frames),
            // Extension: label, then data sub-blocks
            0x21 => at = skip_sub_blocks(bytes, at + 2)?,
            // Image descriptor (10), local color table, LZW code size, data
            0x2c => {
                frames += 1;
                if frames > 1 {
                    return Some(frames);
                }
                let packed = *bytes.get(at + 9)?;
                at += 10;
                if packed & 0x80 != 0 {
                    at += 3 << ((packed & 0x07) + 1);
                }
                at = skip_sub_blocks(bytes, at + 1)?;
            }
            _ => return None,
        }
    }
}

/// Skip GIF data sub-blocks starting at `at`, returning what follows them
fn skip_sub_blocks(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let size = usize::from(*bytes.get(at)?);
        at += 1;
        if size == 0 {
            return Some(at);
        }
        at += size;
    }
}

/// Whether a PNG carries an animation control chunk before its image data
fn png_animated(bytes: &[u8]) -> bool {
    let mut at = 8;
    while let Some(header) = bytes.get(at..at + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        match &header[4..8] {
            b"acTL" => return true,
            b"IDAT" | b"IEND" => return false,
            _ => {}
        }
        // Length, type, data, CRC
        let Some(next) = usize::try_from(length)
            .ok()
            .and_then(|length| at.checked_add(12)?.checked_add(length))
        else {
            return true;
        };
        at = next;
    }
    // Ran out before the image data: unreadable
    true
}

/// Whether a WebP is an extended one with its animation flag set
fn webp_animated(bytes: &[u8]) -> bool {
    match bytes.get(12..16) {
        Some(b"VP8X") => bytes.get(20).is_none_or(|flags| flags & 0x02 != 0),
        Some(b"VP8 " | b"VP8L") => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GIF with `frames` 1x1 frames and no color tables
    fn gif(frames: usize) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
        // A looping application extension, as animated GIFs carry
        bytes.extend_from_slice(&[0x21, 0xff, 0x0b]);
        bytes.extend_from_slice(b"NETSCAPE2.0");
        bytes.extend_from_slice(&[0x03, 0x01, 0x00, 0x00, 0x00]);
        for _ in 0..frames {
            bytes.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
            bytes.extend_from_slice(&[0x02, 0x02, 0x44, 0x01, 0x00]);
        }
        bytes.push(0x3b);
        bytes
    }

    /// A PNG whose chunks are `chunks`, each empty
    fn png(chunks: &[&[u8; 4]]) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        for chunk in chunks {
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            bytes.extend_from_slice(*chunk);
            bytes.extend_from_slice(&[0, 0, 0, 0]);
        }
        bytes
    }

    fn webp(chunk: [u8; 4], flags: u8) -> Vec<u8> {
        let mut bytes = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
        bytes.extend_from_slice(&chunk);
        bytes.extend_from_slice(&[10, 0, 0, 0, flags, 0, 0, 0]);
        bytes
    }

    #[test]
    fn a_gif_with_more_than_one_frame_is_animated() {
        assert!(!is_animated(&gif(1)));
        assert!(is_animated(&gif(2)));
        // Unreadable counts as animated
        assert!(is_animated(&gif(1)[..20]));
    }

    #[test]
    fn a_png_with_an_animation_chunk_is_animated() {
        assert!(!is_animated(&png(&[b"IHDR", b"IDAT", b"IEND"])));
        assert!(is_animated(&png(&[b"IHDR", b"acTL", b"IDAT", b"IEND"])));
    }

    #[test]
    fn a_webp_with_its_animation_flag_is_animated() {
        assert!(!is_animated(&webp(*b"VP8 ", 0)));
        assert!(!is_animated(&webp(*b"VP8X", 0)));
        assert!(is_animated(&webp(*b"VP8X", 0x02)));
    }

    #[test]
    fn other_bytes_are_not_animated() {
        assert!(!is_animated(&[0xff, 0xd8, 0xff, 0xe0]));
    }
}
