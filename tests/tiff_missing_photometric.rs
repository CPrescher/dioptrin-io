#![cfg(feature = "tiff")]
//! Legacy scientific detector TIFFs (e.g. PerkinElmer XRD frames) sometimes omit
//! PhotometricInterpretation on single-channel scalar images. Admit them as
//! BlackIsZero while continuing to reject missing photometric tags on
//! multi-channel images and explicit unknown photometric values.
use dioptrin_io::{
    PixelBuffer, PixelType,
    tiff::{FrameBuffer, Limits, Reader},
};
use std::io::Write;

fn scalar_f32_tiff(
    samples: [f32; 4],
    photometric: Option<u16>,
    samples_per_pixel: u16,
) -> tempfile::NamedTempFile {
    const SHORT: u16 = 3;
    const LONG: u16 = 4;
    let byte_count = 4 * 4 * u32::from(samples_per_pixel);
    let mut entries: Vec<(u16, u16, u32)> = vec![
        (256, SHORT, 2),
        (257, SHORT, 2),
        (258, SHORT, 32),
        (259, SHORT, 1),
    ];
    if let Some(photo) = photometric {
        entries.push((262, SHORT, u32::from(photo)));
    }
    entries.extend([
        (273, LONG, 0), // strip offset, patched below
        (277, SHORT, u32::from(samples_per_pixel)),
        (279, LONG, byte_count),
        (284, SHORT, 1),
        (339, SHORT, 3), // IEEE float
    ]);
    let data_offset = 8 + 2 + 12 * entries.len() as u32 + 4;
    let mut bytes = b"II*\0".to_vec();
    bytes.extend(8u32.to_le_bytes());
    bytes.extend((entries.len() as u16).to_le_bytes());
    for (tag, kind, value) in entries {
        let value = if tag == 273 { data_offset } else { value };
        bytes.extend(tag.to_le_bytes());
        bytes.extend(kind.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        if kind == SHORT {
            bytes.extend((value as u16).to_le_bytes());
            bytes.extend([0, 0]);
        } else {
            bytes.extend(value.to_le_bytes());
        }
    }
    bytes.extend(0u32.to_le_bytes());
    for _ in 0..samples_per_pixel {
        for s in samples {
            bytes.extend(s.to_le_bytes());
        }
    }
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&bytes).unwrap();
    file
}

#[test]
fn missing_photometric_on_single_channel_scalar_defaults_to_black_is_zero() {
    let expected = [12.5_f32, -1.0, 420.25, 0.0];
    let file = scalar_f32_tiff(expected, None, 1);
    let mut reader = Reader::open(file.path(), Limits::default()).unwrap();
    let meta = reader.metadata(0).unwrap();
    assert_eq!(meta.pixel_type, PixelType::F32);
    assert_eq!(meta.photometric_interpretation, 1);
    let mut buffer = FrameBuffer::default();
    reader.read_frame_into(0, &mut buffer).unwrap();
    assert_eq!(
        buffer.pixels().unwrap(),
        &PixelBuffer::F32(expected.to_vec())
    );
}

#[test]
fn missing_photometric_on_multichannel_and_invalid_photometric_are_rejected() {
    let multi = scalar_f32_tiff([1.0, 2.0, 3.0, 4.0], None, 3);
    assert!(Reader::open(multi.path(), Limits::default()).is_err());

    let bogus = scalar_f32_tiff([1.0, 2.0, 3.0, 4.0], Some(999), 1);
    assert!(Reader::open(bogus.path(), Limits::default()).is_err());
}
