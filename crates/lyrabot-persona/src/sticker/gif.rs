//! 收藏表情包时统一转成 GIF：QQ 只把 GIF 显示成表情，静态 JPG/PNG 会显示成普通图片。
//! GIF 原样保存（不重新编码，保留画质与帧）；其他格式缩到长边 [`MAX_SIDE`] 内再转：
//! 静态 PNG/JPEG/WebP 转单帧 GIF，动态 PNG（APNG）与动态 WebP 逐帧转成循环播放的 GIF 动图（保留每帧时长）。

use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, Frame, Frames, ImageDecoder, ImageFormat, Limits, RgbaImage};
use std::io::Cursor;

/// 转换时的长边上限：表情在聊天里显示很小，缩小后 GIF 体积也小得多。
const MAX_SIDE: u32 = 512;
/// 动图帧数上限：逐帧量化较慢，超过时如实拒绝。
const MAX_FRAMES: usize = 300;
/// 解码输出缓冲上限（服务 `MemoryMax=400M`，与出站图片预处理同一量级）。
const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;
/// GIF 调色板量化速度（1 最慢最好，30 最快）；单帧小图取中间值。
const QUANT_SPEED: i32 = 10;

/// 返回可直接入库的 GIF 字节；不支持的格式返回给模型看的原因。
pub fn to_sticker_gif(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let format = image::guess_format(bytes).map_err(|_| "这不是 PNG、JPEG、GIF 或 WebP 图片".to_owned())?;
    let img = match format {
        ImageFormat::Gif => {
            // 只确认能解码，不重新编码
            GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("GIF 无法解码：{e}"))?;
            return Ok(bytes.to_vec());
        }
        ImageFormat::Png => {
            let d = PngDecoder::with_limits(Cursor::new(bytes), limits()).map_err(bad)?;
            if d.is_apng().map_err(bad)? {
                return encode_animation(d.apng().map_err(bad)?.into_frames());
            }
            decode(d)?
        }
        ImageFormat::WebP => {
            let mut d = WebPDecoder::new(Cursor::new(bytes)).map_err(bad)?;
            d.set_limits(limits()).map_err(bad)?;
            if d.has_animation() {
                return encode_animation(d.into_frames());
            }
            decode(d)?
        }
        ImageFormat::Jpeg => {
            let mut d = image::codecs::jpeg::JpegDecoder::new(Cursor::new(bytes)).map_err(bad)?;
            d.set_limits(limits()).map_err(bad)?;
            decode(d)?
        }
        _ => return Err("这不是 PNG、JPEG、GIF 或 WebP 图片".into()),
    };
    let mut out = Vec::new();
    GifEncoder::new_with_speed(&mut out, QUANT_SPEED).encode_frame(Frame::new(fit(img.into_rgba8()))).map_err(gif_err)?;
    Ok(out)
}

/// 逐帧解码、缩放、编码，同一时间只有一帧在内存里。
fn encode_animation(frames: Frames) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut enc = GifEncoder::new_with_speed(&mut out, QUANT_SPEED);
    enc.set_repeat(Repeat::Infinite).map_err(gif_err)?;
    let mut n = 0;
    for f in frames {
        let f = f.map_err(bad)?;
        n += 1;
        if n > MAX_FRAMES {
            return Err(format!("动图超过 {MAX_FRAMES} 帧，太长了，不收藏"));
        }
        let delay = f.delay();
        enc.encode_frame(Frame::from_parts(fit(f.into_buffer()), 0, 0, delay)).map_err(gif_err)?;
    }
    drop(enc);
    if n == 0 {
        return Err("动图里没有可用的帧".into());
    }
    Ok(out)
}

/// 按长边缩到 [`MAX_SIDE`] 内，保持比例；小图不放大。
fn fit(img: RgbaImage) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w.max(h) <= MAX_SIDE {
        return img;
    }
    let scale = MAX_SIDE as f64 / w.max(h) as f64;
    let (nw, nh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
    image::imageops::resize(&img, nw, nh, FilterType::Triangle)
}

fn gif_err(e: image::ImageError) -> String {
    format!("转 GIF 失败：{e}")
}

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_alloc = Some(MAX_DECODED_BYTES);
    l
}

fn bad(e: image::ImageError) -> String {
    format!("图片无法解码：{e}")
}

/// 完整解码并按 EXIF 方向摆正（GIF 不保留 EXIF）。
fn decode(mut d: impl ImageDecoder) -> Result<DynamicImage, String> {
    if d.total_bytes() > MAX_DECODED_BYTES {
        return Err("图片太大，无法转换".into());
    }
    let orientation = d.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(d).map_err(bad)?;
    img.apply_orientation(orientation);
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([200, 30, 30, 255]));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out).write_image(&img, w, h, image::ExtendedColorType::Rgba8).unwrap();
        out
    }

    fn gif_size(b: &[u8]) -> (u32, u32) {
        assert_eq!(image::guess_format(b).unwrap(), ImageFormat::Gif);
        GifDecoder::new(Cursor::new(b)).unwrap().dimensions()
    }

    #[test]
    fn static_images_become_small_gifs() {
        assert_eq!(gif_size(&to_sticker_gif(&png(68, 68)).unwrap()), (68, 68), "小图不放大");
        assert_eq!(gif_size(&to_sticker_gif(&png(1400, 700)).unwrap()), (512, 256), "大图按长边缩到 512");
        let mut jpg = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::new(40, 30)).write_to(&mut Cursor::new(&mut jpg), ImageFormat::Jpeg).unwrap();
        assert_eq!(gif_size(&to_sticker_gif(&jpg).unwrap()), (40, 30));
    }

    /// 动态 PNG/WebP 逐帧转成 GIF 动图：帧数不变、按长边缩小。
    #[test]
    fn animated_png_and_webp_become_animated_gifs() {
        for (name, bytes) in [("apng", &include_bytes!("testdata/anim.png")[..]), ("webp", &include_bytes!("testdata/anim.webp")[..])] {
            let out = to_sticker_gif(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(gif_size(&out), (512, 256), "{name}");
            let frames = GifDecoder::new(Cursor::new(&out)).unwrap().into_frames().collect_frames().unwrap();
            assert_eq!(frames.len(), 3, "{name} 保留全部帧");
            assert_eq!(frames[1].delay().numer_denom_ms(), (100, 1), "{name} 保留帧时长");
        }
    }

    #[test]
    fn gifs_are_kept_byte_for_byte_and_junk_is_rejected() {
        let gif = to_sticker_gif(&png(10, 10)).unwrap();
        assert_eq!(to_sticker_gif(&gif).unwrap(), gif, "GIF 原样保存");
        assert!(to_sticker_gif(b"not an image").unwrap_err().contains("不是"));
        assert!(to_sticker_gif(b"GIF89a broken").is_err());
    }
}
