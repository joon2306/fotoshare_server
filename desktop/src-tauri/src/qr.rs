//! Pairing QR codes: PNG for the `/pair/qr.png` route and SVG for the desktop window.

use qrcode::render::svg;
use qrcode::QrCode;

/// PNG with 10 px modules, the same size as the Python `qrcode` default box size.
pub fn png(data: &str) -> Result<Vec<u8>, String> {
    let code = QrCode::new(data.as_bytes()).map_err(|error| error.to_string())?;
    let image = code.render::<image::Luma<u8>>().module_dimensions(10, 10).build();
    let mut bytes = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

pub fn svg(data: &str) -> Result<String, String> {
    let code = QrCode::new(data.as_bytes()).map_err(|error| error.to_string())?;
    Ok(code.render::<svg::Color>().min_dimensions(240, 240).build())
}
