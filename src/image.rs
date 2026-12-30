//! 图片输入校验：从 data URL 解析宽高，提前拦掉上游会以误导性 403 拒绝的小图。
//!
//! 实测（2026-12-30，api.qwen.ai/compatible-mode/v1）：宽或高 < 10 像素的图片会被上游
//! 以 `403 membership required: upgrade your plan` 拒绝，而 ≥ 10 像素的图片正常返回，
//! 与会员等级无关。这里在本地先判定，给出可操作的错误信息。

use agent2api_wasm_sdk::{Error, Result};

/// 上游实际接受的最小边长（像素）。小于该值的图片会被上游以会员文案拒绝。
pub const MIN_SIDE: u32 = 10;

/// 从 data URL 解析图片宽高；非 data URL 或无法识别时返回 None（交由上游处理）。
pub fn dimensions(url: &str) -> Option<(u32, u32)> {
    let rest = url.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let meta = &rest[..comma];
    if !meta.contains("base64") {
        return None;
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(rest[comma + 1..].trim())
        .ok()?;
    sniff(&bytes)
}

fn sniff(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        // IHDR 紧跟签名：length(4) + "IHDR"(4) + width(4) + height(4)
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((width, height));
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some((width, height));
    }
    if bytes.len() >= 30 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return webp_dimensions(bytes);
    }
    jpeg_dimensions(bytes)
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    match &bytes[12..16] {
        b"VP8 " => {
            // frame tag(3) + start code(3) + width(2) + height(2)
            if bytes.len() < 30 {
                return None;
            }
            let width = u16::from_le_bytes([bytes[26], bytes[27]]) as u32 & 0x3FFF;
            let height = u16::from_le_bytes([bytes[28], bytes[29]]) as u32 & 0x3FFF;
            Some((width, height))
        }
        b"VP8L" => {
            if bytes.len() < 25 {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Some((width, height))
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return None;
            }
            let width = 1 + (bytes[24] as u32 | (bytes[25] as u32) << 8 | (bytes[26] as u32) << 16);
            let height = 1 + (bytes[27] as u32 | (bytes[28] as u32) << 8 | (bytes[29] as u32) << 16);
            Some((width, height))
        }
        _ => None,
    }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        i += 2;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        let length = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if length < 2 || i + length > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        );
        if is_sof && length >= 7 {
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some((width, height));
        }
        i += length;
    }
    None
}

/// 校验 data URL 图片尺寸；过小返回可操作的 400，避免上游的误导性 403。
pub fn check(url: &str) -> Result<()> {
    let Some((width, height)) = dimensions(url) else {
        return Ok(());
    };
    if width < MIN_SIDE || height < MIN_SIDE {
        return Err(Error::http(
            400,
            format!(
                "图片尺寸过小：{width}×{height}，宽和高都至少需要 {MIN_SIDE} 像素（上游对小于 {MIN_SIDE} 像素的图片会返回误导性的会员限制提示，与会员等级无关）"
            ),
        )
        .with_code("qwenintl_image_too_small"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> String {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        use base64::Engine;
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    }

    #[test]
    fn reads_png_dimensions() {
        assert_eq!(dimensions(&png(64, 32)), Some((64, 32)));
    }

    #[test]
    fn rejects_tiny_images_with_actionable_message() {
        let err = check(&png(1, 1)).unwrap_err();
        assert_eq!(err.status, Some(400));
        assert_eq!(err.code.as_deref(), Some("qwenintl_image_too_small"));
        assert!(err.message.contains("10"));
        assert!(check(&png(10, 10)).is_ok());
        assert!(check(&png(64, 64)).is_ok());
    }

    #[test]
    fn ignores_non_data_urls() {
        assert!(check("https://example.com/a.png").is_ok());
        assert!(check("data:image/png;base64,AAAA").is_ok());
    }
}
