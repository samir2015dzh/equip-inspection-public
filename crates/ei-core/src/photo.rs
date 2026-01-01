//! 照片证据：格式识别、可否解码、文件哈希、感知哈希、EXIF 拍摄时间、压缩工作副本。
//!
//! 在双端架构里的位置：主系统（内网）照片处理任务的纯计算部分（双存、指纹库、EXIF 辅助核对，#2、#18 一期第 4 条）。
//! 采集端不调用这里——所有自动校验都是事后校验，提交时一律不拦截（业务规格 已定口径第 2 条）。

use crate::calendar::{FactoryTime, factory_offset};
use chrono::{NaiveDateTime, TimeZone};
use image::GenericImageView;
use image::imageops::FilterType;
use sha2::{Digest, Sha256};
use std::io::Cursor;

/// 感知哈希边长：缩成 8×8 灰度，共 64 位。
const AVERAGE_HASH_SIZE: u32 = 8;
/// 工作副本长边上限（像素）：手机原图 4000 像素级，1600 足够人工看清铭牌字样，体积约降到十分之一（#2 双存口径）。
pub const WORK_COPY_MAX_EDGE: u32 = 1600;
/// 工作副本 JPEG 质量（#2 口径 80）。
pub const WORK_COPY_JPEG_QUALITY: u8 = 80;
/// 解不开、认不出格式时落盘用的扩展名（原样保存，待人工核查，#8 第 5 条）。
pub const UNKNOWN_EXTENSION: &str = ".bin";

/// 按文件头魔数识别图片格式，返回扩展名（含点）；认不出返回 None。
/// HEIC/HEIF（iPhone 默认格式）只认容器、不在这里解码：解不开的按「格式待人工核查」降级（#8 第 5 条）。
pub fn detect_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(".jpg");
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some(".gif");
    }
    if data.starts_with(b"BM") {
        return Some(".bmp");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some(".webp");
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        let brand = &data[8..12];
        if [b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1", b"heis", b"heim"].iter().any(|b| brand == *b) {
            return Some(".heic");
        }
    }
    None
}

/// 图片能否被解码（解码器缺失、文件残缺都返回 false——主系统据此降级为「格式待人工核查」）。
pub fn can_decode(data: &[u8]) -> bool {
    image::load_from_memory(data).is_ok()
}

/// 文件哈希：同一个文件原样重复上传必然相同（业务规格 第 2 条第③层）。
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 感知哈希（均值哈希）：缩放、轻度压缩、转码后的同一张照片仍高度相似（业务规格 第 2 条第③层）。
/// 算法：缩成 8×8 灰度，每个像素与均值比较得 1 位，共 64 位，输出 16 位十六进制。解析失败返回空串。
/// 均值哈希很粗，阈值须用真实铭牌照标定（Q3 待实测标定），命中只标红待人工复核，不自动定罪。
pub fn average_hash_hex(data: &[u8]) -> String {
    let Ok(image) = image::load_from_memory(data) else { return String::new() };
    let small = image.grayscale().resize_exact(AVERAGE_HASH_SIZE, AVERAGE_HASH_SIZE, FilterType::Triangle).to_luma8();
    let pixels: Vec<u32> = small.pixels().map(|p| p.0[0] as u32).collect();
    let mean = pixels.iter().sum::<u32>() as f64 / pixels.len() as f64;
    let bits = pixels.iter().fold(0u64, |acc, p| (acc << 1) | u64::from(*p as f64 >= mean));
    format!("{bits:016x}")
}

/// 两个感知哈希的汉明距离（不同位数）；任一为空或不是十六进制返回 None 表示无法比较。
pub fn hash_distance(a: &str, b: &str) -> Option<u32> {
    let a = u64::from_str_radix(a, 16).ok()?;
    let b = u64::from_str_radix(b, 16).ok()?;
    Some((a ^ b).count_ones())
}

/// 提取 EXIF 拍摄时间，按厂区时区理解（手机相机写的是本地墙上时间）；没有返回 None。
/// 系统相册常把照片转码并抹掉 EXIF，「没有 EXIF」是常态，只影响证据等级（中），不算异常。
pub fn exif_taken_at(data: &[u8]) -> Option<FactoryTime> {
    let exif = exif::Reader::new().read_from_container(&mut Cursor::new(data)).ok()?;
    let field = [exif::Tag::DateTimeOriginal, exif::Tag::DateTimeDigitized, exif::Tag::DateTime]
        .into_iter()
        .find_map(|tag| exif.get_field(tag, exif::In::PRIMARY))?;
    let exif::Value::Ascii(ref values) = field.value else { return None };
    let text = String::from_utf8_lossy(values.first()?).trim_end_matches('\0').trim().to_string();
    let naive = NaiveDateTime::parse_from_str(&text, "%Y:%m:%d %H:%M:%S").ok()?;
    factory_offset().from_local_datetime(&naive).single()
}

/// 生成压缩工作副本（长边不超过 1600、JPEG 质量 80），返回副本字节；解不开返回 None。
pub fn make_work_copy(data: &[u8]) -> Option<Vec<u8>> {
    let image = image::load_from_memory(data).ok()?;
    let (width, height) = image.dimensions();
    let image = if width.max(height) > WORK_COPY_MAX_EDGE {
        image.resize(WORK_COPY_MAX_EDGE, WORK_COPY_MAX_EDGE, FilterType::Triangle)
    } else {
        image
    };
    let mut output = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, WORK_COPY_JPEG_QUALITY);
    image.to_rgb8().write_with_encoder(encoder).ok()?;
    Some(output)
}

/// 生成一张带 EXIF 拍摄时间的 JPEG（测试与冒烟造照片用；不参与业务判定）。
/// `seed` 改变画面内容（不同 seed 的感知哈希不同），`taken_at` 为 None 时不写 EXIF。
pub fn sample_jpeg(seed: u32, taken_at: Option<&FactoryTime>) -> Vec<u8> {
    let image = image::RgbImage::from_fn(64, 48, |x, y| {
        let v = ((x * 7 + y * 13 + seed * 31) % 256) as u8;
        let stripe = if (x / 8 + seed) % 2 == 0 { 255 } else { 0 };
        image::Rgb([v, stripe, 255 - v])
    });
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&image)
        .expect("编码测试图片");
    match taken_at {
        Some(moment) => insert_exif_datetime(&jpeg, &moment.format("%Y:%m:%d %H:%M:%S").to_string()),
        None => jpeg,
    }
}

/// 在 JPEG 的 SOI 之后插入只含 DateTimeOriginal 的 EXIF（APP1）段（小端 TIFF）。
fn insert_exif_datetime(jpeg: &[u8], datetime: &str) -> Vec<u8> {
    let mut text = datetime.as_bytes().to_vec();
    text.push(0); // ASCII 以 NUL 结尾，共 20 字节
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II*\0");
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 偏移
    // IFD0：1 个条目（ExifIFD 指针 0x8769）
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x8769u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&26u32.to_le_bytes()); // Exif IFD 偏移 = 8 + 2 + 12 + 4
    tiff.extend_from_slice(&0u32.to_le_bytes()); // 下一个 IFD：无
    // Exif IFD：1 个条目（DateTimeOriginal 0x9003，ASCII）
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x9003u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
    tiff.extend_from_slice(&(text.len() as u32).to_le_bytes());
    tiff.extend_from_slice(&44u32.to_le_bytes()); // 数据偏移 = 26 + 2 + 12 + 4
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(&text);
    let mut segment = b"Exif\0\0".to_vec();
    segment.extend_from_slice(&tiff);
    let mut output = jpeg[..2].to_vec();
    output.extend_from_slice(&[0xFF, 0xE1]);
    output.extend_from_slice(&((segment.len() + 2) as u16).to_be_bytes());
    output.extend_from_slice(&segment);
    output.extend_from_slice(&jpeg[2..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::parse_moment;

    #[test]
    fn 造图带_exif_能读回且能解码() {
        let taken = parse_moment("2026-01-02T03:04:05+08:00").expect("时刻");
        let data = sample_jpeg(1, Some(&taken));
        assert_eq!(detect_extension(&data), Some(".jpg"));
        assert!(can_decode(&data));
        assert_eq!(exif_taken_at(&data), Some(taken));
        assert!(exif_taken_at(&sample_jpeg(1, None)).is_none());
    }

    #[test]
    fn 感知哈希_同图相同_异图可比() {
        let a = average_hash_hex(&sample_jpeg(1, None));
        let b = average_hash_hex(&sample_jpeg(1, None));
        assert_eq!(hash_distance(&a, &b), Some(0));
        let c = average_hash_hex(&sample_jpeg(2, None));
        assert!(hash_distance(&a, &c).is_some());
        assert_eq!(hash_distance("", &a), None);
        assert_eq!(average_hash_hex(b"not an image"), "");
    }

    #[test]
    fn 工作副本与格式识别() {
        assert!(make_work_copy(&sample_jpeg(3, None)).is_some());
        assert!(make_work_copy(b"garbage").is_none());
        assert_eq!(detect_extension(b"\0\0\0\x18ftypheic...."), Some(".heic"));
        assert_eq!(detect_extension(b"hello"), None);
    }
}
