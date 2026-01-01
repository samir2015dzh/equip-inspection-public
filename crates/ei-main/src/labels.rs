//! 二维码标签排版与 PDF 输出（主系统，内网）——#6 第 2 条「标签补打」。
//!
//! 在双端架构里的位置：标签在内网主系统生成、打印后贴到设备上；标签上的二维码指向外网采集端的填表地址
//! （只含随机令牌，业务规格「其他已讨论要点」）。本模块只管「排版 + 出 PDF」，不碰数据库：
//! 设备清单由页面按账号的事业部范围查好传进来（权限与越权 404 见 web/pages.rs）。
//!
//! 排版口径（#6 第 2 条，含易用性轮「防贴错」补强；与 Python 版 main/label_sheets.py 同口径）：
//!   - 每张标签顶部大字号印设备编号，其下印名称、所属事业部/班组，再下面是二维码；
//!   - 按事业部 → 班组分组，每组从新的一页开始（一组的标签不会和别组混在同一张纸上），
//!     页眉写明「哪个事业部、哪个班组、第几页、共几张」，发给班组长按组核对张贴；
//!   - A4 网格纸版式每组前加一页「张贴核对单」（设备清单 + 已贴勾选栏）；热敏纸一页只能放一张标签，
//!     改为每组前打一张分隔签（写明组名与张数），撕下来时一眼分得清组；
//!   - 每张标签四周印虚线裁剪线（网格不干胶纸是预切的，裁剪线不影响；普通纸打印时照线裁）；
//!   - 单台补打时 A4 网格纸可「从第几格开始打」，用掉一半的不干胶纸能接着用。
//! 标签材质、尺寸与张贴规范属待明确清单第 3 项（实施阶段定），这里的两种版式是常见规格，改尺寸只需改 LAYOUTS。
//!
//! 字体：用 PDF 标准的 Adobe 宋体 CID 字体（STSong-Light，编码 UniGB-UCS2-H），不嵌入字体文件——生成环境（含 Linux 容器）
//! 不需要装任何中文字体，打开/打印 PDF 的电脑由阅读器用本机中文字体显示（同 Python 版口径）。
//! PDF 由本模块直接按 PDF 1.4 规范写出（一个字体、若干页、每页一个压缩内容流），不引第三方 PDF 库；
//! 二维码画成矢量黑块（不是位图），任意缩放都不糊。
//! 【未经实机试打验证】：静区 2 个模块与各排版经验值同 Python 版，须在实施阶段用目标标签纸实际打印、几款常见手机试扫后确认。

use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::io::Write;

/// 没有班组的设备归到这一组，排在本事业部最后。
pub const NO_TEAM: &str = "（未分班组）";

/// 一种标签纸的版式（单位毫米）。columns × rows 个标签格从 (margin_left, margin_top) 起按间距排开。
#[derive(Debug, Clone, Copy)]
pub struct LabelLayout {
    /// 版式键（页面参数 layout）
    pub key: &'static str,
    /// 页面上显示的名字
    pub name: &'static str,
    /// 纸宽
    pub page_width: f64,
    /// 纸高
    pub page_height: f64,
    /// 列数
    pub columns: usize,
    /// 行数
    pub rows: usize,
    /// 标签宽
    pub label_width: f64,
    /// 标签高
    pub label_height: f64,
    /// 左边距
    pub margin_left: f64,
    /// 上边距（A4 网格纸的页眉就印在这片空白里）
    pub margin_top: f64,
    /// 列间距
    pub gap_x: f64,
    /// 行间距
    pub gap_y: f64,
    /// true = 整张多格的网格纸（有页眉、核对单）；false = 一页一签的热敏纸（用分隔签）
    pub sheet: bool,
}

impl LabelLayout {
    /// 每页格数。
    pub fn labels_per_page(&self) -> usize {
        self.columns * self.rows
    }
}

/// 两种常见规格（待明确清单第 3 项：实施时按现场实际纸张改这里即可）：
///  ① A4 不干胶网格纸 21 格：每格 63.5×38.1 mm，3 列 7 行，左边距 7.2、上边距 15.15、列间距 2.5 mm（市售通用规格）。
///     上边距 15 mm 的空白正好印页眉（组名、页码）；
///  ② 热敏标签纸 60×40 mm：标签机一页打一张。
pub const LAYOUTS: [LabelLayout; 2] = [
    LabelLayout {
        key: "a4-21",
        name: "A4 不干胶网格纸（21 格，63.5×38.1 mm）",
        page_width: 210.0,
        page_height: 297.0,
        columns: 3,
        rows: 7,
        label_width: 63.5,
        label_height: 38.1,
        margin_left: 7.2,
        margin_top: 15.15,
        gap_x: 2.5,
        gap_y: 0.0,
        sheet: true,
    },
    LabelLayout {
        key: "thermal-60x40",
        name: "热敏标签纸（60×40 mm，一页一张）",
        page_width: 60.0,
        page_height: 40.0,
        columns: 1,
        rows: 1,
        label_width: 60.0,
        label_height: 40.0,
        margin_left: 0.0,
        margin_top: 0.0,
        gap_x: 0.0,
        gap_y: 0.0,
        sheet: false,
    },
];
/// 默认版式。
pub const DEFAULT_LAYOUT: &str = "a4-21";

/// 按键找版式（认不出的用默认版式）。
pub fn layout_of(key: &str) -> LabelLayout {
    LAYOUTS.iter().copied().find(|l| l.key == key).unwrap_or(LAYOUTS[0])
}

// 标签内的字号（磅）：编号最大、加粗，名称次之，事业部/班组最小。名称过长时在下限内缩小字号，再不够才截断加「…」
const CODE_FONT_SIZE: f64 = 15.0;
const CODE_MIN_FONT_SIZE: f64 = 10.0;
const NAME_FONT_SIZE: f64 = 9.0;
const NAME_MIN_FONT_SIZE: f64 = 6.5;
const TEAM_FONT_SIZE: f64 = 7.5;
const TEAM_MIN_FONT_SIZE: f64 = 6.0;
/// 标签内边距 2 mm：留给模切误差，文字和二维码不压边。
const LABEL_PADDING_MM: f64 = 2.0;
/// 二维码四周留白（静区）的模块数。QR 码规范要求 4 个模块；63.5×38.1 mm 的标签上文字之下剩余高度有限，
/// 取 2 是为了让码本身尽量大。取 2 时手机能否稳定识读【尚无实机试打验证】（同 Python 版），识读不稳就改回 4。
const QR_QUIET_MODULES: usize = 2;
/// 裁剪线灰度（0 黑 1 白）：看得见、不抢眼。
const CROP_LINE_GREY: f64 = 0.55;
/// 裁剪线线宽（磅）：细线，照线裁时不吃掉标签边。
const CROP_LINE_WIDTH: f64 = 0.3;
/// 以下排版系数都是经验值（同 Python 版），依据写在各自旁边；【未经实机试打验证】，实施阶段试打后按实际效果微调。
/// 字号放不下时每次缩小的步长（磅）：0.5 磅的字号差人眼基本分辨不出，编号 15→10 磅最多试 10 次就定下来。
const FONT_SHRINK_STEP: f64 = 0.5;
/// 第一行（编号）基线距内边距顶边 = 字号 × 0.9：中文字身约占 1 个字号高，基线在字身底部往上约一成处。
const FIRST_BASELINE_RATIO: f64 = 0.9;
/// 行距 = 本行字号 × 系数：名称行 1.25；事业部/班组行字更小取 1.3；热敏分隔签各行字号悬殊统一取 1.35。
const NAME_LINE_RATIO: f64 = 1.25;
const TEAM_LINE_RATIO: f64 = 1.3;
const COVER_LINE_RATIO: f64 = 1.35;
/// 编号「描边模拟加粗」的描边线宽（磅）：CID 宋体没有粗体字形，0.35 磅约为 15 磅字笔画宽的四分之一。
const CODE_STROKE_WIDTH: f64 = 0.35;
/// 二维码底边预留 = 内边距 × 0.75；实际画在离底边 内边距 × 0.5 处，差值约 0.5 mm 就是码顶与上一行文字的间隙。
const QR_BOTTOM_PADDING_RATIO: f64 = 0.75;
const QR_BOTTOM_OFFSET_RATIO: f64 = 0.5;
/// A4 页眉字号与位置：印在上边距空白里，离纸顶 9 mm（上边距 15 mm 的中间偏下，不压第一行标签）。
const SHEET_HEADER_FONT_SIZE: f64 = 9.0;
const SHEET_HEADER_FROM_TOP_MM: f64 = 9.0;

/// 毫米 → 磅（PDF 坐标单位）。
fn mm(value: f64) -> f64 {
    value * 72.0 / 25.4
}

/// 要打标签的一台设备。
#[derive(Debug, Clone)]
pub struct LabelDevice {
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组（空 = 未分班组）
    pub team: String,
    /// 二维码里写的采集端填表地址（只含随机令牌）
    pub fill_url: String,
}

fn team_of(device: &LabelDevice) -> &str {
    if device.team.is_empty() { NO_TEAM } else { &device.team }
}

/// 按事业部 → 班组 → 设备编号排序并分组。没有班组的归「（未分班组）」，排在本事业部最后。
pub fn group_devices(devices: &[LabelDevice]) -> Vec<((String, String), Vec<LabelDevice>)> {
    let mut ordered = devices.to_vec();
    ordered.sort_by(|a, b| {
        (&a.division, a.team.is_empty(), team_of(a), &a.code).cmp(&(&b.division, b.team.is_empty(), team_of(b), &b.code))
    });
    let mut groups: Vec<((String, String), Vec<LabelDevice>)> = Vec::new();
    for device in ordered {
        let key = (device.division.clone(), team_of(&device).to_string());
        match groups.last_mut() {
            Some((last, rows)) if *last == key => rows.push(device),
            _ => groups.push((key, vec![device])),
        }
    }
    groups
}

/// 页的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// 标签页
    Labels,
    /// A4：每组的张贴核对单
    Checklist,
    /// 热敏纸：每组前的分隔签
    Cover,
}

/// 排好的一页。
#[derive(Debug, Clone)]
pub struct PlannedPage {
    /// 种类
    pub kind: PageKind,
    /// （事业部, 班组）
    pub group: (String, String),
    /// 本页设备（标签页按格子顺序；核对单/分隔签为本组全部）
    pub devices: Vec<LabelDevice>,
    /// 标签页开头空着的格数（只有整份第一张标签页可能非零）
    pub skip: usize,
    /// 本组第几张标签页
    pub page_in_group: usize,
    /// 本组共几张标签页
    pub pages_in_group: usize,
}

/// 把设备排成页序列。每组从新的一页开始（#6 第 2 条：按事业部/班组分页）。skip_cells 只对第一张标签页生效，
/// 用于单台补打时接着用半张不干胶纸；超出一页格数的按「一页格数减一」截断（至少留一格打标签）；热敏纸忽略。
pub fn plan_pages(devices: &[LabelDevice], layout: &LabelLayout, skip_cells: usize, checklist: bool) -> Vec<PlannedPage> {
    let per_page = layout.labels_per_page();
    let mut skip = if layout.sheet { skip_cells.min(per_page - 1) } else { 0 };
    let mut pages = Vec::new();
    for (group, rows) in group_devices(devices) {
        if layout.sheet && checklist {
            pages.push(PlannedPage { kind: PageKind::Checklist, group: group.clone(), devices: rows.clone(), skip: 0, page_in_group: 0, pages_in_group: 0 });
        } else if !layout.sheet {
            pages.push(PlannedPage { kind: PageKind::Cover, group: group.clone(), devices: rows.clone(), skip: 0, page_in_group: 0, pages_in_group: 0 });
        }
        let mut chunks: Vec<(usize, Vec<LabelDevice>)> = Vec::new();
        let mut remaining: &[LabelDevice] = &rows;
        while !remaining.is_empty() {
            let room = per_page - skip;
            let take = room.min(remaining.len());
            chunks.push((skip, remaining[..take].to_vec()));
            remaining = &remaining[take..];
            skip = 0; // 空格只留在整份 PDF 的第一张标签页
        }
        let total = chunks.len();
        for (index, (chunk_skip, chunk)) in chunks.into_iter().enumerate() {
            pages.push(PlannedPage { kind: PageKind::Labels, group: group.clone(), devices: chunk, skip: chunk_skip, page_in_group: index + 1, pages_in_group: total });
        }
    }
    pages
}

// ---------------------------------------------------------------------------------------------
// 文字度量与 PDF 绘制
// ---------------------------------------------------------------------------------------------

/// 文字宽度（磅）：STSong-Light 在 UniGB-UCS2-H 编码下，ASCII 可见字符按半角（0.5 字号）、其余按全角（1 字号）计，
/// 与字体字典里 /W 声明的宽度一致（阅读器按声明的宽度排字，宽度算错只会挤一点或松一点，不会丢字）。
pub fn text_width(text: &str, size: f64) -> f64 {
    text.chars().map(|c| if (' '..='~').contains(&c) { 0.5 } else { 1.0 }).sum::<f64>() * size
}

/// 在 [min, size] 内找能放下 width 的最大字号；最小字号仍放不下就截断加「…」。返回 (文字, 字号)。
fn fit_text(text: &str, size: f64, min_size: f64, width: f64) -> (String, f64) {
    let mut current = size;
    while current > min_size && text_width(text, current) > width {
        current -= FONT_SHRINK_STEP;
    }
    if text_width(text, current) <= width {
        return (text.to_string(), current);
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() && text_width(&format!("{}…", chars.iter().collect::<String>()), current) > width {
        chars.pop();
    }
    (format!("{}…", chars.iter().collect::<String>()), current)
}

/// 文字转 UniGB-UCS2-H 的十六进制串（UCS-2 大端）；基本平面以外的字符（如部分 emoji）换成「?」。
fn ucs2_hex(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 4);
    for c in text.chars() {
        let code = if (c as u32) <= 0xFFFF { c as u32 } else { '?' as u32 };
        out.push_str(&format!("{code:04X}"));
    }
    out
}

/// 一页的内容流（PDF 绘图指令）。
struct Canvas {
    ops: String,
}

impl Canvas {
    fn new() -> Canvas {
        Canvas { ops: String::new() }
    }

    fn text(&mut self, x: f64, y: f64, size: f64, text: &str) {
        self.ops.push_str(&format!("BT /F1 {size:.2} Tf {x:.2} {y:.2} Td <{}> Tj ET\n", ucs2_hex(text)));
    }

    /// 描边 + 填充的文字（模拟加粗）。
    fn bold_text(&mut self, x: f64, y: f64, size: f64, text: &str) {
        self.ops.push_str(&format!("q {CODE_STROKE_WIDTH:.2} w 2 Tr BT /F1 {size:.2} Tf {x:.2} {y:.2} Td <{}> Tj ET Q\n", ucs2_hex(text)));
    }

    /// 虚线裁剪框。
    fn crop_box(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.ops.push_str(&format!("q {CROP_LINE_GREY:.2} G {CROP_LINE_WIDTH:.2} w [2 2] 0 d {x:.2} {y:.2} {width:.2} {height:.2} re S Q\n"));
    }

    /// 实线小方框（核对单的「已贴」勾选栏）。
    fn square(&mut self, x: f64, y: f64, side: f64) {
        self.ops.push_str(&format!("q 0.6 w {x:.2} {y:.2} {side:.2} {side:.2} re S Q\n"));
    }

    /// 二维码：(x, y) 为左下角、side 为含静区的边长。纠错等级 M（约 15% 污损仍可识读，适合车间环境）。
    fn qr(&mut self, url: &str, x: f64, y: f64, side: f64) {
        let Ok(code) = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M) else { return };
        let width = code.width();
        let colors = code.to_colors();
        let modules = width + 2 * QR_QUIET_MODULES;
        let unit = side / modules as f64;
        self.ops.push_str("q 0 g\n");
        for row in 0..width {
            // 同一行连续的黑块合成一个矩形，内容流小一些
            let mut column = 0;
            while column < width {
                if colors[row * width + column] == qrcode::Color::Dark {
                    let start = column;
                    while column < width && colors[row * width + column] == qrcode::Color::Dark {
                        column += 1;
                    }
                    let left = x + (start + QR_QUIET_MODULES) as f64 * unit;
                    let top = y + side - (row + QR_QUIET_MODULES) as f64 * unit;
                    self.ops.push_str(&format!("{left:.3} {:.3} {:.3} {unit:.3} re\n", top - unit, (column - start) as f64 * unit));
                } else {
                    column += 1;
                }
            }
        }
        self.ops.push_str("f Q\n");
    }
}

/// 画一张标签：顶部编号（大字加粗）→ 名称 → 事业部/班组 → 二维码。(x, y) 是标签左下角（磅）。
fn draw_label(canvas: &mut Canvas, device: &LabelDevice, x: f64, y: f64, layout: &LabelLayout) {
    let (width, height, padding) = (mm(layout.label_width), mm(layout.label_height), mm(LABEL_PADDING_MM));
    canvas.crop_box(x, y, width, height);
    let inner = width - 2.0 * padding;
    let mut cursor = y + height - padding;
    let (code, size) = fit_text(&device.code, CODE_FONT_SIZE, CODE_MIN_FONT_SIZE, inner);
    cursor -= size * FIRST_BASELINE_RATIO;
    canvas.bold_text(x + padding, cursor, size, &code);
    let (name, size) = fit_text(&device.name, NAME_FONT_SIZE, NAME_MIN_FONT_SIZE, inner);
    cursor -= size * NAME_LINE_RATIO;
    canvas.text(x + padding, cursor, size, &name);
    let (team, size) = fit_text(&format!("{} / {}", device.division, team_of(device)), TEAM_FONT_SIZE, TEAM_MIN_FONT_SIZE, inner);
    cursor -= size * TEAM_LINE_RATIO;
    canvas.text(x + padding, cursor, size, &team);
    // 二维码占文字下方剩余的正方形空间，水平居中
    let side = (cursor - y - padding * QR_BOTTOM_PADDING_RATIO).min(inner);
    canvas.qr(&device.fill_url, x + (width - side) / 2.0, y + padding * QR_BOTTOM_OFFSET_RATIO, side);
}

/// A4 网格纸页眉：组名、页码、张数，提醒按组核对张贴。
fn draw_sheet_header(canvas: &mut Canvas, layout: &LabelLayout, page: &PlannedPage, total_in_group: usize, printed_on: &str) {
    let (division, team) = &page.group;
    canvas.text(
        mm(layout.margin_left),
        mm(layout.page_height - SHEET_HEADER_FROM_TOP_MM),
        SHEET_HEADER_FONT_SIZE,
        &format!(
            "{division} / {team}　第 {}/{} 页　本组共 {total_in_group} 张　打印于 {printed_on}　请发给班组长按组核对张贴",
            page.page_in_group, page.pages_in_group
        ),
    );
}

/// A4 张贴核对单：本组设备清单 + 「已贴」勾选栏，班组长贴完逐行打勾。一组超过一页的接着下一页写。返回若干页。
fn draw_checklist(layout: &LabelLayout, page: &PlannedPage, printed_on: &str) -> Vec<Canvas> {
    let (division, team) = &page.group;
    let mut pages = vec![Canvas::new()];
    let (left, top) = (mm(20.0), mm(layout.page_height - 25.0));
    let canvas = pages.last_mut().expect("至少一页");
    canvas.text(left, top, 16.0, &format!("二维码标签张贴核对单：{division} / {team}"));
    canvas.text(
        left,
        top - mm(8.0),
        10.0,
        &format!("共 {} 张，打印于 {printed_on}。贴完逐行打勾；标签与设备编号对不上的不要贴，交回设备员。", page.devices.len()),
    );
    // 列位置：序号、设备编号、设备名称、已贴（行高 7 mm，表头在标题下 18 mm）
    let columns = [left, left + mm(14.0), left + mm(60.0), left + mm(140.0)];
    let mut y = top - mm(18.0);
    for (column, title) in columns.iter().zip(["序号", "设备编号", "设备名称", "已贴"]) {
        canvas.text(*column, y, 10.0, title);
    }
    for (index, device) in page.devices.iter().enumerate() {
        y -= mm(7.0);
        if y < mm(20.0) {
            pages.push(Canvas::new());
            y = mm(layout.page_height - 25.0);
        }
        let canvas = pages.last_mut().expect("至少一页");
        canvas.text(columns[0], y, 10.0, &(index + 1).to_string());
        canvas.text(columns[1], y, 10.0, &device.code);
        let (name, size) = fit_text(&device.name, 10.0, 7.0, mm(76.0));
        canvas.text(columns[2], y, size, &name);
        canvas.square(columns[3] + mm(1.0), y - mm(1.0), mm(4.0));
    }
    pages
}

/// 热敏纸分隔签：组名 + 张数 + 编号范围，夹在每组标签前面。
fn draw_cover(layout: &LabelLayout, page: &PlannedPage, printed_on: &str) -> Canvas {
    let mut canvas = Canvas::new();
    let (division, team) = &page.group;
    let padding = mm(LABEL_PADDING_MM);
    let width = mm(layout.page_width) - 2.0 * padding;
    canvas.crop_box(0.0, 0.0, mm(layout.page_width), mm(layout.page_height));
    let first = page.devices.first().map(|d| d.code.as_str()).unwrap_or_default();
    let last = page.devices.last().map(|d| d.code.as_str()).unwrap_or_default();
    let lines = [
        (division.clone(), 11.0),
        (team.clone(), 11.0),
        (format!("共 {} 张", page.devices.len()), 9.0),
        (format!("{first} 至 {last}"), 7.5),
        (format!("打印于 {printed_on}"), 7.0),
    ];
    let mut y = mm(layout.page_height) - padding;
    for (text, size) in lines {
        let (text, size) = fit_text(&text, size, 6.0, width);
        y -= size * COVER_LINE_RATIO;
        canvas.text(padding, y, size, &text);
    }
    canvas
}

/// 生成标签 PDF，返回字节。printed_on 是打印日期（厂区日期，显式时区，不取本机时区）。
/// devices 为空时调用方应先拦下（页面提示「没有可打印的设备」），这里不生成空白 PDF。
pub fn render_labels_pdf(devices: &[LabelDevice], layout: &LabelLayout, skip_cells: usize, checklist: bool, printed_on: &str) -> Vec<u8> {
    let group_sizes: std::collections::HashMap<(String, String), usize> =
        group_devices(devices).into_iter().map(|(group, rows)| (group, rows.len())).collect();
    let mut canvases = Vec::new();
    for page in plan_pages(devices, layout, skip_cells, checklist) {
        match page.kind {
            PageKind::Checklist => canvases.extend(draw_checklist(layout, &page, printed_on)),
            PageKind::Cover => canvases.push(draw_cover(layout, &page, printed_on)),
            PageKind::Labels => {
                let mut canvas = Canvas::new();
                if layout.sheet {
                    draw_sheet_header(&mut canvas, layout, &page, group_sizes.get(&page.group).copied().unwrap_or(0), printed_on);
                }
                for (offset, device) in page.devices.iter().enumerate() {
                    let slot = page.skip + offset;
                    let (column, row) = (slot % layout.columns, slot / layout.columns);
                    let x = mm(layout.margin_left + column as f64 * (layout.label_width + layout.gap_x));
                    let y = mm(layout.page_height - layout.margin_top - (row + 1) as f64 * layout.label_height - row as f64 * layout.gap_y);
                    draw_label(&mut canvas, device, x, y, layout);
                }
                canvases.push(canvas);
            }
        }
    }
    write_pdf(&canvases, mm(layout.page_width), mm(layout.page_height))
}

/// 按 PDF 1.4 写出文件：1 目录、2 页树、3–5 字体（Type0 → CIDFontType0 → 字体描述），之后每页「页对象 + 内容流」。
fn write_pdf(pages: &[Canvas], width: f64, height: f64) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = Vec::new();
    let first_page_object = 6;
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", first_page_object + i * 2)).collect();
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    objects.push(format!("<< /Type /Pages /Count {} /Kids [{}] >>", pages.len(), kids.join(" ")).into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type0 /BaseFont /STSong-Light /Encoding /UniGB-UCS2-H /DescendantFonts [4 0 R] >>".to_vec());
    // ASCII（CID 1–95）按半角 500、其余默认全角 1000，与 text_width 的度量一致
    objects.push(
        b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /STSong-Light /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 2 >> \
/FontDescriptor 5 0 R /DW 1000 /W [1 95 500] >>"
            .to_vec(),
    );
    objects.push(
        b"<< /Type /FontDescriptor /FontName /STSong-Light /Flags 6 /FontBBox [-25 -254 1000 880] /ItalicAngle 0 /Ascent 880 /Descent -120 \
/CapHeight 880 /StemV 93 >>"
            .to_vec(),
    );
    for (index, page) in pages.iter().enumerate() {
        let content_object = first_page_object + index * 2 + 1;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width:.2} {height:.2}] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_object} 0 R >>"
            )
            .into_bytes(),
        );
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        let _ = encoder.write_all(page.ops.as_bytes());
        let compressed = encoder.finish().unwrap_or_default();
        let mut stream = format!("<< /Length {} /Filter /FlateDecode >>\nstream\n", compressed.len()).into_bytes();
        stream.extend_from_slice(&compressed);
        stream.extend_from_slice(b"\nendstream");
        objects.push(stream);
    }
    let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_at = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R /Info << /Title <FEFF{}> >> >>\nstartxref\n{xref_at}\n%%EOF\n", objects.len() + 1, ucs2_hex("设备点检二维码标签")).as_bytes(),
    );
    out
}

/// 设备详情页上直接显示的二维码（SVG，内嵌页面，不用另开图片地址）。
pub fn qr_svg(url: &str) -> String {
    match qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M) {
        Ok(code) => code.render::<qrcode::render::svg::Color<'_>>().min_dimensions(160, 160).quiet_zone(true).build(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(code: &str, division: &str, team: &str) -> LabelDevice {
        LabelDevice { code: code.into(), name: format!("虚构设备 {code}"), division: division.into(), team: team.into(), fill_url: format!("http://collector.example/f/{code}TOKEN") }
    }

    #[test]
    fn 按事业部班组分组且未分班组排最后() {
        let devices = vec![device("B-2", "B事业部", ""), device("A-2", "A事业部", ""), device("A-1", "A事业部", "一班"), device("A-3", "A事业部", "一班")];
        let groups = group_devices(&devices);
        let keys: Vec<(String, String)> = groups.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(keys, vec![("A事业部".into(), "一班".into()), ("A事业部".into(), NO_TEAM.into()), ("B事业部".into(), NO_TEAM.into())]);
        assert_eq!(groups[0].1.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(), vec!["A-1", "A-3"]);
    }

    #[test]
    fn 每组另起一页_跳格只对第一张标签页生效() {
        let layout = layout_of("a4-21");
        let mut devices: Vec<LabelDevice> = (0..25).map(|i| device(&format!("A-{i:02}"), "A事业部", "一班")).collect();
        devices.push(device("B-01", "B事业部", "二班"));
        let pages = plan_pages(&devices, &layout, 5, true);
        let kinds: Vec<PageKind> = pages.iter().map(|p| p.kind).collect();
        // 甲：核对单 + 两张标签页（16 + 9），乙：核对单 + 一张标签页
        assert_eq!(kinds, vec![PageKind::Checklist, PageKind::Labels, PageKind::Labels, PageKind::Checklist, PageKind::Labels]);
        assert_eq!((pages[1].skip, pages[1].devices.len(), pages[1].pages_in_group), (5, 16, 2));
        assert_eq!((pages[2].skip, pages[2].devices.len()), (0, 9));
        assert_eq!(pages[4].skip, 0, "跳格只留在整份第一张标签页");
        // 跳格超过一页：截断到一页格数减一，至少留一格
        assert_eq!(plan_pages(&devices[..1], &layout, 99, false)[0].skip, 20);
    }

    #[test]
    fn 热敏纸每组前一张分隔签_一页一张() {
        let layout = layout_of("thermal-60x40");
        let devices = vec![device("A-1", "A事业部", ""), device("A-2", "A事业部", "")];
        let pages = plan_pages(&devices, &layout, 3, true);
        assert_eq!(pages.iter().map(|p| p.kind).collect::<Vec<_>>(), vec![PageKind::Cover, PageKind::Labels, PageKind::Labels]);
        assert!(pages.iter().all(|p| p.skip == 0), "热敏纸忽略跳格");
    }

    #[test]
    fn 生成的_pdf_结构完整() {
        for layout in LAYOUTS {
            let pdf = render_labels_pdf(&[device("101-01", "A事业部", "一班")], &layout, 0, true, "2026-12-12");
            let text = String::from_utf8_lossy(&pdf);
            assert!(pdf.starts_with(b"%PDF-1.4") && text.trim_end().ends_with("%%EOF"));
            assert!(text.contains("/STSong-Light") && text.contains("/UniGB-UCS2-H"));
            // xref 里每个对象的偏移都指向「n 0 obj」（按字节定位：文件里有压缩流，不能当 UTF-8 文本切片）
            let tail = String::from_utf8_lossy(&pdf[pdf.len() - 64..]).to_string();
            let xref_at: usize = tail.rsplit("startxref\n").next().and_then(|t| t.lines().next()).and_then(|t| t.parse().ok()).expect("startxref");
            let table = String::from_utf8_lossy(&pdf[xref_at..]).to_string();
            for (index, line) in table.lines().skip(3).take_while(|l| l.ends_with(" n ")).enumerate() {
                let offset: usize = line[..10].parse().expect("偏移");
                assert!(pdf[offset..].starts_with(format!("{} 0 obj", index + 1).as_bytes()), "对象 {} 偏移对得上", index + 1);
            }
        }
    }

    #[test]
    fn 名称过长先缩字号再截断() {
        let (text, size) = fit_text("很长很长很长很长很长很长很长很长很长很长很长很长的设备名称", 9.0, 6.5, 100.0);
        assert!(size >= 6.5 && text.ends_with('…') && text_width(&text, size) <= 100.0);
        let (text, size) = fit_text("101-01", 15.0, 10.0, 200.0);
        assert_eq!((text.as_str(), size), ("101-01", 15.0));
    }
}
