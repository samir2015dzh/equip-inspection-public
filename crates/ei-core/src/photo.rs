//! 照片证据：格式识别、可否解码、文件哈希、感知哈希、EXIF 拍摄时间、压缩工作副本。
//!
//! 在双端架构里的位置：主系统（内网）照片处理任务的纯计算部分（双存、指纹库、EXIF 辅助核对，#2、#18 一期第 4 条）。
//! 采集端不调用这里——所有自动校验都是事后校验，提交时一律不拦截（业务规格 已定口径第 2 条）。
//!
//! 解码上限（工单 #54）：照片来自外网采集端，解码是外网数据在内网被解析最重的一步。所有解码都走 [`decode_limited`]：
//! 先只读图片头拿宽高，单边或总像素超限直接判「无法识别」、不解码；解码时再给解码器设内存上限。
//! 只解 jpeg、png、webp 三种（gif、bmp 不编进来，点检照片不会是这两种）。超限、格式不支持、文件残缺一律按「无法识别」
//! 走主系统现有的「格式待人工核查」标红路径，不丢记录、不拒整条（需求§2：自动校验都是事后校验）。

use crate::calendar::{FactoryTime, factory_offset};
use chrono::{NaiveDateTime, TimeZone};
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Cursor;
use std::sync::OnceLock;

/// 感知哈希边长：缩成 8×8 灰度，共 64 位。
const AVERAGE_HASH_SIZE: u32 = 8;
/// 工作副本长边上限（像素）：手机原图 4000 像素级，1600 足够人工看清铭牌字样，体积约降到十分之一（#2 双存口径）。
pub const WORK_COPY_MAX_EDGE: u32 = 1600;
/// 工作副本 JPEG 质量（#2 口径 80）。
pub const WORK_COPY_JPEG_QUALITY: u8 = 80;
/// 解不开、认不出格式时落盘用的扩展名（原样保存，待人工核查，#8 第 5 条）。
pub const UNKNOWN_EXTENSION: &str = ".bin";

/// 解码上限·单边像素（`PHOTO_DECODE_MAX_EDGE`）：常见手机原图长边 4000–9000，一亿像素机型高像素模式长边约 12000，留余量取 16000。
pub const DECODE_MAX_EDGE: u32 = 16_000;
/// 解码上限·总像素（`PHOTO_DECODE_MAX_PIXELS`）：常见手机原图 1200 万–5000 万像素，一亿像素机型高像素模式约 1.08 亿，取 1.2 亿。
/// 更大的原图受采集端单张 15 MB 上限本就进不来；文件小、像素大的只能是特制图片（「解压炸弹」）。
pub const DECODE_MAX_PIXELS: u64 = 120_000_000;
/// 解码上限·单图解码内存（`PHOTO_DECODE_MAX_MB`，MB）：1.2 亿像素 RGB 输出约 343 MB，取 400 MB（库默认 512 MB）。
/// 带透明通道或 16 位色深的超大 PNG 会先撞上这条，同样判「无法识别」。
pub const DECODE_MAX_MB: u64 = 400;

/// 照片解码上限（工单 #54）。默认值见上面三个常量，部署时可用同名环境变量调（非法值或 0 按默认）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// 宽、高各自不超过这么多像素
    pub max_edge: u32,
    /// 宽×高不超过这么多像素
    pub max_pixels: u64,
    /// 解码器单图分配内存上限（字节），含输出缓冲
    pub max_alloc_bytes: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        DecodeLimits { max_edge: DECODE_MAX_EDGE, max_pixels: DECODE_MAX_PIXELS, max_alloc_bytes: DECODE_MAX_MB * 1024 * 1024 }
    }
}

impl DecodeLimits {
    /// 按环境变量 `PHOTO_DECODE_MAX_EDGE` / `PHOTO_DECODE_MAX_PIXELS` / `PHOTO_DECODE_MAX_MB` 取值，没设、非法或 0 按默认。
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// 同 [`DecodeLimits::from_env`]，取值函数由调用方给（测试用，免得改进程环境变量）。
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let read = |name: &str| lookup(name).and_then(|v| v.trim().replace('_', "").parse::<u64>().ok()).filter(|v| *v > 0);
        let defaults = DecodeLimits::default();
        DecodeLimits {
            max_edge: read("PHOTO_DECODE_MAX_EDGE").map_or(defaults.max_edge, |v| v.min(u64::from(u32::MAX)) as u32),
            max_pixels: read("PHOTO_DECODE_MAX_PIXELS").unwrap_or(defaults.max_pixels),
            max_alloc_bytes: read("PHOTO_DECODE_MAX_MB").map_or(defaults.max_alloc_bytes, |mb| mb.saturating_mul(1024 * 1024)),
        }
    }

    /// 进程内生效的上限：第一次用到时读一次环境变量，之后不再读（改了要重启照片车道所在进程）。
    pub fn current() -> &'static DecodeLimits {
        static CURRENT: OnceLock<DecodeLimits> = OnceLock::new();
        CURRENT.get_or_init(DecodeLimits::from_env)
    }
}

/// 照片解不开的原因（只用于日志；业务上一律按「无法识别」处理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeRefusal {
    /// 不是 jpeg、png、webp（含 gif、bmp、HEIC 与认不出的数据）
    UnsupportedFormat,
    /// 超出解码上限（单边、总像素或解码内存），没有解码像素
    ExceedsLimits(String),
    /// 解码器报错：文件残缺等
    Failed(String),
}

impl DecodeRefusal {
    /// 照片车道记日志用：超限可能是特制图片，记警告；格式不支持、文件残缺是常见情况，记普通信息。
    pub fn log(&self, photo_name: &str) {
        match self {
            DecodeRefusal::ExceedsLimits(_) => tracing::warn!("照片 {photo_name} 按无法识别处理：{self}"),
            _ => tracing::info!("照片 {photo_name} 按无法识别处理：{self}"),
        }
    }
}

impl fmt::Display for DecodeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeRefusal::UnsupportedFormat => write!(f, "格式不在可解码之列（只解 jpeg、png、webp）"),
            DecodeRefusal::ExceedsLimits(detail) => write!(f, "超出解码上限：{detail}"),
            DecodeRefusal::Failed(reason) => write!(f, "解码失败：{reason}"),
        }
    }
}

fn refusal_of(error: ImageError) -> DecodeRefusal {
    match error {
        ImageError::Limits(limit) => DecodeRefusal::ExceedsLimits(limit.to_string()),
        ImageError::Unsupported(_) => DecodeRefusal::UnsupportedFormat,
        other => DecodeRefusal::Failed(other.to_string()),
    }
}

/// 受限解码（工单 #54，本模块所有解码的唯一入口）：认格式 → 只读图片头拿宽高并比上限 → 带内存上限解码像素。
/// 超限的在读完图片头时就判掉，不分配像素缓冲。
pub fn decode_limited(data: &[u8], limits: &DecodeLimits) -> Result<DynamicImage, DecodeRefusal> {
    decode_with_orientation(data, limits).map(|(image, _)| image)
}

/// 同 [`decode_limited`]，另外给出拍摄方向标记（工单 #99）：手机竖着拍的照片，像素常按横着存、只在 EXIF 里记「看的时候转 90 度」。
/// 返回的像素没有转；认不出方向的按不用转算。
fn decode_with_orientation(data: &[u8], limits: &DecodeLimits) -> Result<(DynamicImage, Orientation), DecodeRefusal> {
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| DecodeRefusal::Failed(e.to_string()))?;
    if !matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)) {
        return Err(DecodeRefusal::UnsupportedFormat);
    }
    let mut decoder_limits = Limits::default();
    decoder_limits.max_image_width = Some(limits.max_edge);
    decoder_limits.max_image_height = Some(limits.max_edge);
    decoder_limits.max_alloc = Some(limits.max_alloc_bytes);
    reader.limits(decoder_limits);
    // into_decoder 只读图片头，并按上面的单边上限核对宽高
    let mut decoder = reader.into_decoder().map_err(refusal_of)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(DecodeRefusal::Failed("宽或高为 0".into()));
    }
    if u64::from(width) * u64::from(height) > limits.max_pixels {
        return Err(DecodeRefusal::ExceedsLimits(format!("{width}×{height} 超过总像素上限 {}", limits.max_pixels)));
    }
    // 输出缓冲本身也算进内存上限（库的 decode() 同样这么记账）
    if decoder.total_bytes() > limits.max_alloc_bytes {
        return Err(DecodeRefusal::ExceedsLimits(format!(
            "{width}×{height} 解码需 {} 字节，超过解码内存上限 {}",
            decoder.total_bytes(),
            limits.max_alloc_bytes
        )));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    DynamicImage::from_decoder(decoder).map(|image| (image, orientation)).map_err(refusal_of)
}

/// 一次解码出的照片计算结果（照片车道用：一张照片只解码一次，感知哈希与工作副本都从同一份像素算）。
#[derive(Debug, Clone)]
pub struct Decoded {
    /// 感知哈希（同 [`average_hash_hex`]）
    pub average_hash: String,
    /// 压缩工作副本（同 [`make_work_copy`]）
    pub work_copy: Vec<u8>,
}

/// 受限解码一次，算出感知哈希与压缩工作副本；解不开（含超限）返回原因，调用方按「格式待人工核查」降级。
pub fn analyze(data: &[u8]) -> Result<Decoded, DecodeRefusal> {
    analyze_with(data, DecodeLimits::current())
}

/// 同 [`analyze`]，上限由调用方给（测试用）。
pub fn analyze_with(data: &[u8], limits: &DecodeLimits) -> Result<Decoded, DecodeRefusal> {
    let (image, orientation) = decode_with_orientation(data, limits)?;
    // 感知哈希仍按没转过的像素算：指纹库里几年的老照片都是这么算的，改了就比不上了。灰度大图是临时值，算完即释放，不与缩图同时占内存
    let average_hash = average_hash_of(&image);
    let work_copy = work_copy_of(image, orientation).ok_or_else(|| DecodeRefusal::Failed("工作副本编码失败".into()))?;
    Ok(Decoded { average_hash, work_copy })
}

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

/// 图片能否被解码（解码器缺失、文件残缺、超出解码上限都返回 false——主系统据此降级为「格式待人工核查」）。
pub fn can_decode(data: &[u8]) -> bool {
    decode_limited(data, DecodeLimits::current()).is_ok()
}

/// 文件哈希：同一个文件原样重复上传必然相同（业务规格 第 2 条第③层）。
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 感知哈希（均值哈希）：缩放、轻度压缩、转码后的同一张照片仍高度相似（业务规格 第 2 条第③层）。
/// 算法：缩成 8×8 灰度，每个像素与均值比较得 1 位，共 64 位，输出 16 位十六进制。解析失败返回空串。
/// 均值哈希很粗，阈值须用真实铭牌照标定（Q3 待实测标定），命中只标红待人工复核，不自动定罪。
pub fn average_hash_hex(data: &[u8]) -> String {
    match decode_limited(data, DecodeLimits::current()) {
        Ok(image) => average_hash_of(&image),
        Err(_) => String::new(),
    }
}

fn average_hash_of(image: &DynamicImage) -> String {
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

/// 生成压缩工作副本（长边不超过 1600、JPEG 质量 80），返回副本字节；解不开（含超出解码上限）返回 None。
/// 缩图用按面积取平均的 `thumbnail`（#54 起）：直接写进小图，不像 `resize` 那样先开一块「原宽×新高×16 字节」的浮点中间缓冲，
/// 4000×3000 照片处理峰值从约 113 MB 降到约 46 MB；副本只给人看，不参与指纹，换缩图方法不影响查重。
pub fn make_work_copy(data: &[u8]) -> Option<Vec<u8>> {
    let (image, orientation) = decode_with_orientation(data, DecodeLimits::current()).ok()?;
    work_copy_of(image, orientation)
}

/// 副本里不带 EXIF，拍摄方向要直接转进像素，不然竖拍的照片在页面上是躺着的、铭牌编号看不清（工单 #99）。先缩小再转，不多占内存。
fn work_copy_of(image: DynamicImage, orientation: Orientation) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    let mut small = if width.max(height) > WORK_COPY_MAX_EDGE {
        let resized = image.thumbnail(WORK_COPY_MAX_EDGE, WORK_COPY_MAX_EDGE);
        drop(image); // 原尺寸像素缩完即放，不等函数结束
        resized
    } else {
        image
    };
    small.apply_orientation(orientation);
    let mut output = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, WORK_COPY_JPEG_QUALITY);
    small.into_rgb8().write_with_encoder(encoder).ok()?;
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

/// 造一张「文件小、像素大」的特制 JPEG（测试与冒烟用）：把 [`sample_jpeg`] 图片头（SOF0）里的宽高改成给定值，
/// 实际数据只有几 KB。解码入口应在读完图片头时就按超限判掉（#54）。
pub fn sample_oversized_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut data = sample_jpeg(1, None);
    let sof = data.windows(2).position(|w| w == [0xFF, 0xC0]).expect("样例 JPEG 带 SOF0");
    data[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
    data[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
    data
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

    /// 按给定宽高造一张有纹理的照片（测试用）。
    fn textured(width: u32, height: u32) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8]))
    }

    fn jpeg_of(image: &image::RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(image).expect("编码 JPEG");
        out
    }

    fn png_of(image: &image::RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        image.write_with_encoder(image::codecs::png::PngEncoder::new(&mut out)).expect("编码 PNG");
        out
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// 改写 PNG 的 IHDR 宽高并重算校验（同上，PNG 版）。
    fn png_with_declared_size(width: u32, height: u32) -> Vec<u8> {
        let mut data = png_of(&textured(8, 8));
        // 8 字节签名 + 4 字节长度 + "IHDR"，之后是宽、高
        data[16..20].copy_from_slice(&width.to_be_bytes());
        data[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&data[12..29]);
        data[29..33].copy_from_slice(&crc.to_be_bytes());
        data
    }

    /// 旧算法（#54 之前，无上限的 load_from_memory）的感知哈希，用来证明换入口后指纹不变。
    fn legacy_average_hash(data: &[u8]) -> String {
        let image = image::load_from_memory(data).expect("解码");
        average_hash_of(&image)
    }

    #[test]
    fn 解码上限_文件小像素大的特制图片判无法识别() {
        let limits = DecodeLimits::default();
        for data in [
            sample_oversized_jpeg(60_000, 60_000), // 单边超限
            sample_oversized_jpeg(15_000, 15_000), // 单边没超、总像素 2.25 亿超限
            png_with_declared_size(100_000, 100_000),
            png_with_declared_size(15_000, 15_000),
            png_with_declared_size(u32::MAX >> 1, 2),
        ] {
            assert!(data.len() < 10_000, "特制图片本身很小");
            assert!(matches!(decode_limited(&data, &limits), Err(DecodeRefusal::ExceedsLimits(_))), "应判超限");
            assert!(!can_decode(&data));
            assert!(analyze(&data).is_err());
            assert_eq!(average_hash_hex(&data), "");
            assert!(make_work_copy(&data).is_none());
        }
    }

    #[test]
    fn 解码上限_三个值各自生效() {
        let limits = DecodeLimits { max_edge: 100, max_pixels: 5_000, max_alloc_bytes: 1024 * 1024 };
        assert!(decode_limited(&png_of(&textured(60, 60)), &limits).is_ok());
        assert!(matches!(decode_limited(&png_of(&textured(101, 10)), &limits), Err(DecodeRefusal::ExceedsLimits(_))), "单边");
        assert!(matches!(decode_limited(&png_of(&textured(80, 80)), &limits), Err(DecodeRefusal::ExceedsLimits(_))), "总像素");
        let memory = DecodeLimits { max_edge: 10_000, max_pixels: 100_000_000, max_alloc_bytes: 1024 * 1024 };
        // 1000×1000 RGB 输出缓冲 3 MB，超过 1 MB 内存上限
        assert!(matches!(decode_limited(&jpeg_of(&textured(1000, 1000)), &memory), Err(DecodeRefusal::ExceedsLimits(_))), "内存");
        assert!(decode_limited(&jpeg_of(&textured(500, 500)), &memory).is_ok());
    }

    #[test]
    fn 解码上限_环境变量取值与回落() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
        assert_eq!(DecodeLimits::from_lookup(env(&[])), DecodeLimits::default());
        let set = DecodeLimits::from_lookup(env(&[("PHOTO_DECODE_MAX_EDGE", "20000"), ("PHOTO_DECODE_MAX_PIXELS", "200_000_000"), ("PHOTO_DECODE_MAX_MB", " 600 ")]));
        assert_eq!(set, DecodeLimits { max_edge: 20_000, max_pixels: 200_000_000, max_alloc_bytes: 600 * 1024 * 1024 });
        let bad = DecodeLimits::from_lookup(env(&[("PHOTO_DECODE_MAX_EDGE", "0"), ("PHOTO_DECODE_MAX_PIXELS", "很多"), ("PHOTO_DECODE_MAX_MB", "-1")]));
        assert_eq!(bad, DecodeLimits::default());
    }

    #[test]
    fn 解码上限_gif_bmp_与认不出的判无法识别_webp_照常() {
        let gif: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
        assert_eq!(detect_extension(gif), Some(".gif"));
        // 1×1 24 位 BMP：14 字节文件头 + 40 字节信息头 + 一行 4 字节（3 字节像素 + 1 字节补齐）
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&58u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);
        bmp.extend_from_slice(&[0, 0, 255, 0]);
        assert_eq!(detect_extension(&bmp), Some(".bmp"));
        let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
        for data in [gif, bmp.as_slice(), heic.as_slice(), b"garbage".as_slice()] {
            assert_eq!(decode_limited(data, &DecodeLimits::default()).err(), Some(DecodeRefusal::UnsupportedFormat));
            assert!(!can_decode(data));
        }
        // 残缺的 JPEG（只剩开头，图片头不全）：认得格式、解不开
        let jpeg = sample_jpeg(2, None);
        assert!(matches!(decode_limited(&jpeg[..24], &DecodeLimits::default()), Err(DecodeRefusal::Failed(_))));
        // webp 先保留（真机清单确认没有 webp 再去）
        let mut webp = Vec::new();
        textured(64, 48).write_with_encoder(image::codecs::webp::WebPEncoder::new_lossless(&mut webp)).expect("编码 webp");
        assert_eq!(detect_extension(&webp), Some(".webp"));
        assert!(analyze(&webp).is_ok());
    }

    #[test]
    fn 正常手机照片照常出副本与指纹_指纹与旧算法一致() {
        // 调试版构建靠 Cargo.toml 给图片库开的优化才跑得动真实尺寸（不开时这条要一分多钟）
        for (width, height) in [(4000, 3000), (8000, 6000)] {
            let data = jpeg_of(&textured(width, height));
            let decoded = analyze(&data).expect("正常照片应能解码");
            let work = image::load_from_memory(&decoded.work_copy).expect("副本能解");
            assert_eq!((work.width(), work.height()), (WORK_COPY_MAX_EDGE, WORK_COPY_MAX_EDGE * 3 / 4), "{width}×{height} 副本尺寸");
            assert_eq!(decoded.average_hash.len(), 16);
            assert_eq!(decoded.average_hash, legacy_average_hash(&data), "感知哈希须与旧算法一致，历史指纹照样可比");
            assert_eq!(decoded.work_copy, make_work_copy(&data).expect("副本"));
        }
        let png = png_of(&textured(1200, 900));
        let decoded = analyze(&png).expect("PNG 照常");
        assert_eq!(decoded.average_hash, legacy_average_hash(&png));
    }

    #[test]
    fn 工作副本与格式识别() {
        assert!(make_work_copy(&sample_jpeg(3, None)).is_some());
        assert!(make_work_copy(b"garbage").is_none());
        assert_eq!(detect_extension(b"\0\0\0\x18ftypheic...."), Some(".heic"));
        assert_eq!(detect_extension(b"hello"), None);
    }
    /// 手机竖拍的照片像素横着存、只在 EXIF 里记方向：副本不带 EXIF，要转正了再存；感知哈希不随方向变（工单 #99）。
    #[test]
    fn 工作副本按拍摄方向转正_感知哈希不变() {
        let plain = sample_jpeg(3, None);
        // 只含方向标记（0x0112 = 6：看的时候顺时针转 90 度）的 EXIF 段
        let mut segment = b"Exif\0\0II*\0".to_vec();
        segment.extend_from_slice(&8u32.to_le_bytes());
        segment.extend_from_slice(&1u16.to_le_bytes());
        segment.extend_from_slice(&0x0112u16.to_le_bytes());
        segment.extend_from_slice(&3u16.to_le_bytes());
        segment.extend_from_slice(&1u32.to_le_bytes());
        segment.extend_from_slice(&6u32.to_le_bytes());
        segment.extend_from_slice(&0u32.to_le_bytes());
        let mut rotated = plain[..2].to_vec();
        rotated.extend_from_slice(&[0xFF, 0xE1]);
        rotated.extend_from_slice(&((segment.len() + 2) as u16).to_be_bytes());
        rotated.extend_from_slice(&segment);
        rotated.extend_from_slice(&plain[2..]);
        let size = |data: &[u8]| image::load_from_memory(data).expect("解码").dimensions();
        assert_eq!(size(&make_work_copy(&plain).expect("副本")), (64, 48));
        assert_eq!(size(&make_work_copy(&rotated).expect("副本")), (48, 64), "竖拍的副本是竖的");
        assert_eq!(average_hash_hex(&rotated), average_hash_hex(&plain), "查重口径不变");
    }
}
