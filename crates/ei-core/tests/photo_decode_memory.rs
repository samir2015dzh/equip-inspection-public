//! 工单 #54 验收①「进程内存不暴涨」：用记账分配器量出解码特制图片时的内存峰值。
//!
//! 单独成一个测试程序（自己的全局分配器），整个文件只有一条测试，免得别的测试并行分配干扰峰值读数。

use ei_core::photo::{self, DecodeLimits};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// 量一段代码执行期间比开始时多占的内存峰值（字节）。
fn peak_during(run: impl FnOnce()) -> usize {
    let base = CURRENT.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    run();
    PEAK.load(Ordering::SeqCst) - base
}

const MB: usize = 1024 * 1024;

fn real_jpeg(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8]));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&image).expect("编码");
    out
}

#[test]
fn 特制图片解码不暴涨内存_正常照片内存有数() {
    let limits = DecodeLimits::default();
    // 头里声称 1.4 亿–36 亿像素的特制 JPEG：不设上限时解码器会按声称尺寸申请几百 MB 到十几 GB
    for (width, height) in [(12_000u16, 12_000u16), (16_000, 16_000), (60_000, 60_000)] {
        let bomb = photo::sample_oversized_jpeg(width, height);
        let peak = peak_during(|| assert!(photo::decode_limited(&bomb, &limits).is_err()));
        assert!(peak < 4 * MB, "{width}×{height} 特制图片解码多占 {} KB，应在读完图片头时就判掉", peak / 1024);
    }
    // 对照：一张 4000×3000 的正常照片出副本与指纹，峰值是 1200 万像素×3 字节的像素缓冲（约 34 MB）加算感知哈希的灰度图（约 11 MB）。
    // #54 之前三处各解一次、缩图走浮点中间缓冲，同一张照片峰值约 113 MB
    let normal = real_jpeg(4000, 3000);
    let peak = peak_during(|| assert!(photo::analyze_with(&normal, &limits).is_ok()));
    assert!(peak > 34 * MB, "记账分配器应量到正常解码的像素缓冲，实际 {} MB", peak / MB);
    assert!(peak < 80 * MB, "4000×3000 照片处理峰值 {} MB 偏高", peak / MB);
    eprintln!("4000×3000 照片处理内存峰值约 {} MB", peak / MB);
}
