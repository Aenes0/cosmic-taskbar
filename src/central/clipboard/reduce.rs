// SPDX-License-Identifier: GPL-3.0-only

//! A copied picture, as the history keeps it: not bigger than it has to be.

use std::io::Cursor;

/// A kept picture's longest side, at most.
pub const IMAGE_MAX_SIDE: u32 = 2048;
/// A kept picture's size as a PNG, at most.
pub const IMAGE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Smaller tries to fit the size limit, at most, after the first.
const SHRINKS: u32 = 8;

/// A PNG to keep: as it came when within both limits; else scaled down (never
/// up) to fit the side, then re-encoded, smaller again while it is still over
/// the size limit. None when it is not an image the `image` crate reads.
pub fn image(png: &[u8]) -> Option<Vec<u8>> {
    let picture = image::load_from_memory(png).ok()?;
    if png.len() <= IMAGE_MAX_BYTES && picture.width().max(picture.height()) <= IMAGE_MAX_SIDE {
        return Some(png.to_vec());
    }
    let mut side = IMAGE_MAX_SIDE;
    let mut encoded = Vec::new();
    for _ in 0..=SHRINKS {
        let scaled = if picture.width().max(picture.height()) > side {
            picture.resize(side, side, image::imageops::FilterType::Triangle)
        } else {
            picture.clone()
        };
        encoded.clear();
        scaled.write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png).ok()?;
        if encoded.len() <= IMAGE_MAX_BYTES {
            break;
        }
        side = (side * 3 / 4).max(1);
    }
    // Out of tries (hardly possible: the last side is a few hundred pixels):
    // the smallest one made is still better than none.
    Some(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::new(width, height)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn a_small_image_is_kept_as_it_came() {
        let small = png(64, 48);

        assert_eq!(image(&small), Some(small));
    }

    #[test]
    fn a_huge_image_is_scaled_down_to_the_side() {
        let huge = png(4096, 1024);

        let kept = image(&huge).expect("a PNG the image crate reads");

        let picture = image::load_from_memory(&kept).unwrap();
        assert_eq!((picture.width(), picture.height()), (IMAGE_MAX_SIDE, IMAGE_MAX_SIDE / 4));
        assert!(kept.len() <= IMAGE_MAX_BYTES);
    }

    #[test]
    fn what_is_not_an_image_is_refused() {
        assert_eq!(image(b"not really a png"), None);
        assert_eq!(image(&[]), None);
    }
}
