use super::*;
use crate::pyrowave::{gpu::fixture::Image, tests::configuration};
use std::path::PathBuf;

#[test]
#[ignore = "requires the frame-fence PyroWave build and a matching Vulkan render node"]
fn release_fence_belongs_to_the_encoder_that_submitted_the_image() {
    let path = PathBuf::from(std::env::var_os("AMATERASU_PYROWAVE_LIBRARY").unwrap());
    let runtime = Runtime::load_gpu(&path).unwrap();
    // SAFETY: the versioned query and both encoder handles belong to this runtime.
    let signaled = unsafe {
        runtime
            .api
            ._library
            .get::<unsafe extern "C" fn(Handle) -> u32>(
                b"pyrowave_amaterasu_frame_fence_signaled_v1\0",
            )
            .unwrap()
    };
    let completed = |encoder: &Encoder| {
        let _device = runtime.device.lock().unwrap();
        // SAFETY: the encoder is live and its submission cannot change under the lock.
        unsafe { signaled(encoder.handle) }
    };
    let config = configuration();
    let mut first = runtime.encoder(config.width, config.height).unwrap();
    let mut second = runtime.encoder(config.width, config.height).unwrap();
    assert_eq!(completed(&first), 0);
    assert_eq!(completed(&second), 0);

    let encode = |encoder: &mut Encoder, level: f32| {
        let image = Image::create(
            runtime.gpu_context().unwrap(),
            config.width,
            config.height,
            false,
            level,
        )
        .unwrap();
        // SAFETY: the fixture owns the DMA-BUF and its acquire fence through retirement.
        let bytes = unsafe { encoder.encode_gpu(&image.frame, &config) }.unwrap();
        drop(image);
        assert_eq!(completed(encoder), 1);
        let decoded = runtime.decode(&bytes, config.width, config.height).unwrap();
        let luma = &decoded[..(config.width * config.height) as usize];
        let expected = (level * 255.0).round() as u8;
        assert!(luma.iter().all(|pixel| pixel.abs_diff(expected) <= 2));
    };
    encode(&mut first, 0.25);
    assert_eq!(completed(&second), 0);
    encode(&mut second, 0.75);
    encode(&mut first, 0.5);
}
