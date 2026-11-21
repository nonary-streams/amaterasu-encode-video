//! Convert sRGB BGRA into the pinned encoder's CPU plane layouts.
use super::color::OutputColor;

pub(super) fn bgra_to_nv12(
    bytes: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    color: OutputColor,
) -> Vec<u8> {
    let (width, height, stride) = (width as usize, height as usize, stride as usize);
    let mut output = vec![0; width * height * 3 / 2];
    let coefficients = color.coefficients(false);
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let (mut cb, mut cr) = (0.0, 0.0);
            for dy in 0..2 {
                for dx in 0..2 {
                    let i = (y + dy) * stride + (x + dx) * 4;
                    let (luma, u, v) = sample(&bytes[i..], coefficients);
                    output[(y + dy) * width + x + dx] = quantize(luma);
                    cb += u;
                    cr += v;
                }
            }
            let chroma = width * height + y / 2 * width + x;
            output[chroma] = quantize(cb / 4.0);
            output[chroma + 1] = quantize(cr / 4.0);
        }
    }
    output
}
pub(super) fn bgra_to_yuv444(
    bytes: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    color: OutputColor,
) -> Vec<u8> {
    let (width, height, stride) = (width as usize, height as usize, stride as usize);
    let area = width * height;
    let mut output = vec![0; area * 3];
    let coefficients = color.coefficients(false);
    for y in 0..height {
        for x in 0..width {
            let (luma, cb, cr) = sample(&bytes[y * stride + x * 4..], coefficients);
            let index = y * width + x;
            output[index] = quantize(luma);
            output[index + area] = quantize(cb);
            output[index + 2 * area] = quantize(cr);
        }
    }
    output
}

fn sample(pixel: &[u8], [cr, luma, cb]: [[f32; 4]; 3]) -> (f32, f32, f32) {
    let (b, g, r) = (
        f32::from(pixel[0]),
        f32::from(pixel[1]),
        f32::from(pixel[2]),
    );
    let apply = |row: [f32; 4]| row[0] * r + row[1] * g + row[2] * b + 255.0 * row[3];
    (apply(luma), apply(cb), apply(cr))
}

fn quantize(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_chroma_retains_adjacent_colors_in_separate_planes() {
        let input = [0, 0, 255, 255, 255, 0, 0, 255, 17, 17, 17, 17];
        assert_eq!(
            bgra_to_yuv444(&input, 2, 1, 12, OutputColor::new(false, None)),
            [54, 18, 99, 255, 255, 116]
        );
    }

    #[test]
    fn primaries_use_full_range_bt709_and_ignore_stride_padding() {
        for (bgra, expected) in [
            ([0, 0, 0, 255], [0, 128, 128]),
            ([255, 255, 255, 0], [255, 128, 128]),
            ([0, 0, 255, 0], [54, 99, 255]),
            ([255, 0, 0, 0], [18, 255, 116]),
            ([0, 255, 0, 0], [182, 30, 12]),
        ] {
            let mut input = vec![77; 24];
            for y in 0..2 {
                for x in 0..2 {
                    input[y * 12 + x * 4..y * 12 + x * 4 + 4].copy_from_slice(&bgra);
                }
            }
            let output = bgra_to_nv12(&input, 2, 2, 12, OutputColor::new(false, None));
            assert_eq!(&output[..4], &[expected[0]; 4]);
            assert_eq!(&output[4..], &expected[1..]);
        }
    }
}
