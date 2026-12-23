//! Reads the camera model from a photo, without decoding it.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// The header is near the start in every format that has it.
const LOOK_AT: u64 = 256 * 1024;
const TAG_MODEL: u16 = 0x0110;

pub fn camera_model(photo: &Path) -> Option<String> {
    let mut start = Vec::new();
    File::open(photo).ok()?.take(LOOK_AT).read_to_end(&mut start).ok()?;
    find_model(&start)
}

/// NEF, ARW, CR2 and DNG are TIFF files; JPEG, CR3 and others have a small TIFF inside.
fn find_model(data: &[u8]) -> Option<String> {
    (0..data.len().saturating_sub(8))
        .filter(|i| matches!(&data[*i..*i + 4], b"II*\0" | b"MM\0*"))
        .find_map(|i| model_in_tiff(&data[i..]))
}

fn model_in_tiff(tiff: &[u8]) -> Option<String> {
    let little = tiff[0] == b'I';
    let bytes = |at: usize, count: usize| tiff.get(at..at.checked_add(count)?);
    let u16_at = |at| {
        let b = bytes(at, 2)?.try_into().ok()?;
        Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    };
    let u32_at = |at| {
        let b = bytes(at, 4)?.try_into().ok()?;
        Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) } as usize)
    };
    let table = u32_at(4)?;
    for entry in 0..usize::from(u16_at(table)?) {
        let at = table + 2 + entry * 12;
        if u16_at(at)? != TAG_MODEL {
            continue;
        }
        let length = u32_at(at + 4)?;
        // Up to four bytes are stored in place of the offset.
        let start = if length <= 4 { at + 8 } else { u32_at(at + 8)? };
        let text = bytes(start, length.min(64))?;
        let text = text.split(|b| *b == 0).next().unwrap_or_default();
        let text = std::str::from_utf8(text).ok()?.trim();
        return (!text.is_empty()).then(|| text.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiff(model: &str) -> Vec<u8> {
        let mut data = b"MM\0*\0\0\0\x08\0\x01\x01\x10\0\x02".to_vec();
        data.extend((model.len() as u32 + 1).to_be_bytes());
        data.extend(26_u32.to_be_bytes());
        data.extend([0; 4]);
        data.extend(model.as_bytes());
        data.push(0);
        data
    }

    #[test]
    fn finds_the_model_at_the_start_or_inside() {
        assert_eq!(find_model(&tiff("NIKON Z 8")).as_deref(), Some("NIKON Z 8"));
        let mut inside = b"\xff\xd8 II*\0 not a header".to_vec();
        inside.extend(tiff("EOS R5"));
        assert_eq!(find_model(&inside).as_deref(), Some("EOS R5"));
    }

    #[test]
    fn damaged_headers_are_no_model() {
        let whole = tiff("NIKON Z 8");
        for length in 0..whole.len() - 1 {
            assert_eq!(find_model(&whole[..length]), None);
        }
        assert_eq!(find_model(b"II*\0\xff\xff\xff\xff\xff\xff\xff\xff"), None);
    }
}
