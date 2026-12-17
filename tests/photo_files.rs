use digital_avatar_rust::services::tuqu::image_extension;

fn encoded(format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(4, 4, image::Rgb([200, 100, 50])).write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

#[test]
fn a_jpeg_result_is_saved_as_jpg() {
    assert_eq!(image_extension(&encoded(image::ImageFormat::Jpeg)), "jpg");
}

#[test]
fn a_png_result_is_saved_as_png() {
    assert_eq!(image_extension(&encoded(image::ImageFormat::Png)), "png");
}

#[test]
fn a_webp_result_is_saved_as_webp() {
    assert_eq!(image_extension(&encoded(image::ImageFormat::WebP)), "webp");
}
