# -*- coding: utf-8 -*-
"""二维码标签排版与 PDF 输出（主系统，内网）——工单 #6 第 2 条「标签补打」。

在双端架构里的位置：标签在内网主系统生成、打印后贴到设备上；标签上的二维码指向外网采集端的填表地址
（只含随机令牌，需求「其他已讨论要点」）。本模块只管「排版 + 出 PDF」，不碰数据库：
设备清单由视图层按账号的事业部范围查好传进来（权限见 main/views_admin.py）。

排版口径（工单 #6 第 2 条，含易用性轮「防贴错」补强）：
  - 每张标签顶部大字号印设备编号，其下印名称、所属事业部/班组，再下面是二维码；
  - 按事业部 → 班组分组，每组从新的一页开始（一组的标签不会和别组混在同一张纸上），
    页眉写明「哪个事业部、哪个班组、第几页、共几张」，发给班组长按组核对张贴；
  - A4 网格纸版式每组前加一页「张贴核对单」（设备清单 + 已贴勾选栏）；热敏纸一页只能放一张标签，
    改为每组前打一张分隔签（写明组名与张数），撕下来时一眼分得清组；
  - 每张标签四周印虚线裁剪线（网格不干胶纸是预切的，裁剪线不影响；普通纸打印时照线裁）；
  - 单台补打时 A4 网格纸可「从第几格开始打」，用掉一半的不干胶纸能接着用。
标签材质、尺寸与张贴规范属待明确清单第 3 项（实施阶段定），这里的两种版式是常见规格，改尺寸只需改 LAYOUTS。

字体：默认用 PDF 标准的 Adobe 宋体 CID 字体（STSong-Light），不嵌入字体文件——生成环境（含 Linux 容器）
不需要装任何中文字体；打开/打印 PDF 的电脑由阅读器用本机中文字体显示。若现场打印机驱动或阅读器显示不了，
设环境变量 LABEL_FONT_FILE 指向一个 TrueType 中文字体文件，改为嵌入该字体。
"""
import io
import os
from dataclasses import dataclass
from itertools import groupby

import qrcode
from reportlab.lib.units import mm
from reportlab.lib.utils import ImageReader
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.cidfonts import UnicodeCIDFont
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.pdfgen import canvas

from common.business_calendar import factory_now

NO_TEAM = "（未分班组）"

PAGE_LABELS = "labels"        # 标签页
PAGE_CHECKLIST = "checklist"  # A4：每组的张贴核对单
PAGE_COVER = "cover"          # 热敏纸：每组前的分隔签


@dataclass(frozen=True)
class LabelLayout:
    """一种标签纸的版式（单位毫米）。columns × rows 个标签格从 (margin_left, margin_top) 起按间距排开。"""
    key: str
    name: str
    page_width: float
    page_height: float
    columns: int
    rows: int
    label_width: float
    label_height: float
    margin_left: float
    margin_top: float
    gap_x: float
    gap_y: float
    sheet: bool                 # True=整张多格的网格纸（有页眉、核对单）；False=一页一签的热敏纸（用分隔签）

    @property
    def labels_per_page(self):
        return self.columns * self.rows


# 两种常见规格（待明确清单第 3 项：实施时按现场实际纸张改这里即可）：
#  ① A4 不干胶网格纸 21 格：每格 63.5×38.1 mm，3 列 7 行，左边距 7.2、上边距 15.15、列间距 2.5 mm（市售通用规格）。
#     上边距 15 mm 的空白正好印页眉（组名、页码）；
#  ② 热敏标签纸 60×40 mm：标签机一页打一张。
LAYOUTS = {
    "a4-21": LabelLayout("a4-21", "A4 不干胶网格纸（21 格，63.5×38.1 mm）", 210, 297, 3, 7, 63.5, 38.1,
                         7.2, 15.15, 2.5, 0, True),
    "thermal-60x40": LabelLayout("thermal-60x40", "热敏标签纸（60×40 mm，一页一张）", 60, 40, 1, 1, 60, 40,
                                 0, 0, 0, 0, False),
}
DEFAULT_LAYOUT = "a4-21"

# 标签内的字号（磅）：编号最大、加粗，名称次之，事业部/班组最小。名称过长时在下限内缩小字号，再不够才截断加「…」
CODE_FONT_SIZE, CODE_MIN_FONT_SIZE = 15, 10
NAME_FONT_SIZE, NAME_MIN_FONT_SIZE = 9, 6.5
TEAM_FONT_SIZE, TEAM_MIN_FONT_SIZE = 7.5, 6
LABEL_PADDING = 2 * mm          # 标签内边距：留给模切误差，文字和二维码不压边
# 二维码四周留白（静区）的模块数。QR 码规范要求 4 个模块；63.5×38.1 mm 的 A4 网格标签上文字之下剩余高度有限，
# 取 2 是为了让码本身尽量大。取 2 时手机能否稳定识读【尚无实机试打验证】：须在实施阶段用目标标签纸实际打印、
# 用几款常见手机（含国产安卓自带扫码）试扫后确认；识读不稳就改回 4（码会相应缩小）。
QR_QUIET_MODULES = 2
CROP_LINE_GREY = 0.55           # 裁剪线灰度（0 黑 1 白）：看得见、不抢眼

# 以下排版系数都是经验值，依据写在各自旁边；同样【未经实机试打验证】，实施阶段试打后按实际效果微调。
# 字号放不下时每次缩小的步长（磅）：0.5 磅的字号差人眼基本分辨不出，又能让编号 15→10 磅最多试 10 次就定下来
FONT_SHRINK_STEP = 0.5
# 第一行（编号）基线距标签内边距顶边 = 字号 × 0.9：中文字身约占 1 个字号高，基线在字身底部往上约一成处，
# 取 0.9 让字顶贴着内边距、不出界也不空出一截
FIRST_BASELINE_RATIO = 0.9
# 行距 = 本行字号 × 系数。正文排版常用 1.2–1.5 倍字号：名称行 1.25；事业部/班组行字更小，取 1.3 稍放宽免得挤成一团；
# 热敏分隔签各行字号悬殊（11→7 磅），统一取 1.35 保证大字下面那行不顶上来
NAME_LINE_RATIO = 1.25
TEAM_LINE_RATIO = 1.3
COVER_LINE_RATIO = 1.35
# 编号「描边模拟加粗」的描边线宽（磅）：CID 宋体没有粗体字形，0.35 磅约为 15 磅字笔画宽的四分之一，加粗明显又不糊成一片
CODE_STROKE_WIDTH = 0.35
# 二维码底边与标签底边的留白 = 内边距 × 0.75：码的四周已有静区留白，底边不必再留满一个内边距，省下的高度给码放大
QR_BOTTOM_PADDING_RATIO = 0.75
# 二维码实际画在离标签底边 内边距 × 0.5 处：与上面预留的 0.75 之差（0.25 个内边距，约 0.5 mm）就是码顶与上一行文字的间隙
QR_BOTTOM_OFFSET_RATIO = 0.5

_FONT_NAME = None


def _font():
    """注册并返回标签用字体名（见模块说明：默认不嵌入的宋体 CID 字体，可用 LABEL_FONT_FILE 改为嵌入 TTF）。"""
    global _FONT_NAME
    if _FONT_NAME is None:
        font_file = os.environ.get("LABEL_FONT_FILE", "").strip()
        if font_file:
            pdfmetrics.registerFont(TTFont("LabelFont", font_file))
            _FONT_NAME = "LabelFont"
        else:
            pdfmetrics.registerFont(UnicodeCIDFont("STSong-Light"))
            _FONT_NAME = "STSong-Light"
    return _FONT_NAME


# ---------------------------------------------------------------- 分组与分页（纯计算，便于测试）

def group_devices(devices):
    """按事业部 → 班组 → 设备编号排序并分组，返回 [((事业部, 班组), [设备, ...]), ...]。

    devices 的每项是含 code/name/division/team 的映射（数据库行或字典）。没有班组的归「（未分班组）」，排在本事业部最后。
    """
    def team_of(device):
        return device["team"] or NO_TEAM

    def sort_key(device):
        return (device["division"], device["team"] in (None, ""), team_of(device), device["code"])

    ordered = sorted(devices, key=sort_key)
    return [(key, list(rows)) for key, rows in groupby(ordered, key=lambda d: (d["division"], team_of(d)))]


def plan_pages(devices, layout, skip_cells=0, checklist=True):
    """把设备排成页序列。每页是一个字典：
        kind      labels / checklist / cover
        group     (事业部, 班组)
        devices   本页的设备（标签页：按格子顺序；核对单：本组全部）
        skip      标签页开头空着的格数（只有第一张标签页可能非零）
        page_in_group / pages_in_group  本组第几张标签页 / 本组共几张标签页
    每组从新的一页开始（工单 #6 第 2 条：按事业部/班组分页）。skip_cells 只对第一张标签页生效，
    用于单台补打时接着用半张不干胶纸；超出一页格数的按一页格数减一截断（至少留一格打标签）。
    """
    per_page = layout.labels_per_page
    skip = max(0, min(int(skip_cells or 0), per_page - 1)) if layout.sheet else 0
    pages = []
    for group, rows in group_devices(devices):
        if layout.sheet and checklist:
            pages.append({"kind": PAGE_CHECKLIST, "group": group, "devices": rows, "skip": 0})
        elif not layout.sheet:
            pages.append({"kind": PAGE_COVER, "group": group, "devices": rows, "skip": 0})
        chunks, remaining = [], list(rows)
        while remaining:
            room = per_page - skip
            chunks.append((skip, remaining[:room]))
            remaining = remaining[room:]
            skip = 0                         # 空格只留在整份 PDF 的第一张标签页
        for index, (chunk_skip, chunk) in enumerate(chunks, start=1):
            pages.append({"kind": PAGE_LABELS, "group": group, "devices": chunk, "skip": chunk_skip,
                          "page_in_group": index, "pages_in_group": len(chunks)})
    return pages


# ---------------------------------------------------------------- 绘制

def _fit_text(text, font, size, min_size, width):
    """在 [min_size, size] 内找能放下 width 的最大字号；最小字号仍放不下就截断加「…」。返回 (文字, 字号)。"""
    current = size
    while current > min_size and pdfmetrics.stringWidth(text, font, current) > width:
        current -= FONT_SHRINK_STEP
    if pdfmetrics.stringWidth(text, font, current) <= width:
        return text, current
    while text and pdfmetrics.stringWidth(text + "…", font, current) > width:
        text = text[:-1]
    return text + "…", current


def _qr_image(url):
    qr = qrcode.QRCode(error_correction=qrcode.constants.ERROR_CORRECT_M, border=QR_QUIET_MODULES, box_size=10)
    qr.add_data(url)
    qr.make(fit=True)
    buffer = io.BytesIO()
    qr.make_image(fill_color="black", back_color="white").save(buffer, format="PNG")
    buffer.seek(0)
    return ImageReader(buffer)


def _draw_crop_box(pdf, x, y, width, height):
    """标签四周的虚线裁剪线。"""
    pdf.saveState()
    pdf.setStrokeGray(CROP_LINE_GREY)
    pdf.setLineWidth(0.3)
    pdf.setDash(2, 2)
    pdf.rect(x, y, width, height, stroke=1, fill=0)
    pdf.restoreState()


def _draw_label(pdf, device, fill_url, x, y, layout):
    """画一张标签：顶部编号（大字加粗）→ 名称 → 事业部/班组 → 二维码。(x, y) 是标签左下角。"""
    font = _font()
    width, height = layout.label_width * mm, layout.label_height * mm
    _draw_crop_box(pdf, x, y, width, height)
    inner_width = width - 2 * LABEL_PADDING
    cursor = y + height - LABEL_PADDING

    code, size = _fit_text(device["code"], font, CODE_FONT_SIZE, CODE_MIN_FONT_SIZE, inner_width)
    cursor -= size * FIRST_BASELINE_RATIO
    pdf.saveState()
    pdf.setLineWidth(CODE_STROKE_WIDTH)
    text = pdf.beginText(x + LABEL_PADDING, cursor)
    text.setFont(font, size)
    text.setTextRenderMode(2)   # 描边+填充：CID 字体没有粗体，用描边模拟加粗，远看更醒目
    text.textOut(code)
    pdf.drawText(text)
    pdf.restoreState()

    name, size = _fit_text(device["name"] or "", font, NAME_FONT_SIZE, NAME_MIN_FONT_SIZE, inner_width)
    cursor -= size * NAME_LINE_RATIO
    pdf.setFont(font, size)
    pdf.drawString(x + LABEL_PADDING, cursor, name)

    team_text = f"{device['division']} / {device['team'] or NO_TEAM}"
    team_text, size = _fit_text(team_text, font, TEAM_FONT_SIZE, TEAM_MIN_FONT_SIZE, inner_width)
    cursor -= size * TEAM_LINE_RATIO
    pdf.setFont(font, size)
    pdf.drawString(x + LABEL_PADDING, cursor, team_text)

    # 二维码占文字下方剩余的正方形空间，水平居中
    qr_side = min(cursor - y - LABEL_PADDING * QR_BOTTOM_PADDING_RATIO, inner_width)
    pdf.drawImage(_qr_image(fill_url), x + (width - qr_side) / 2, y + LABEL_PADDING * QR_BOTTOM_OFFSET_RATIO, qr_side, qr_side)


def _draw_sheet_header(pdf, layout, page, total_in_group, printed_on):
    """A4 网格纸页眉（印在上边距空白里）：组名、页码、张数，提醒按组核对张贴。"""
    division, team = page["group"]
    pdf.setFont(_font(), 9)
    pdf.drawString(layout.margin_left * mm, (layout.page_height - 9) * mm,
                   f"{division} / {team}　第 {page['page_in_group']}/{page['pages_in_group']} 页　"
                   f"本组共 {total_in_group} 张　打印于 {printed_on}　请发给班组长按组核对张贴")


def _draw_checklist(pdf, layout, page, printed_on):
    """A4 张贴核对单：本组设备清单 + 「已贴」勾选栏，班组长贴完逐行打勾。"""
    font = _font()
    division, team = page["group"]
    left, top = 20 * mm, (layout.page_height - 25) * mm
    pdf.setFont(font, 16)
    pdf.drawString(left, top, f"二维码标签张贴核对单：{division} / {team}")
    pdf.setFont(font, 10)
    pdf.drawString(left, top - 8 * mm, f"共 {len(page['devices'])} 张，打印于 {printed_on}。贴完逐行打勾；"
                                        f"标签与设备编号对不上的不要贴，交回设备员。")
    row_height, y = 7 * mm, top - 18 * mm
    columns = ((left, "序号"), (left + 14 * mm, "设备编号"), (left + 60 * mm, "设备名称"), (left + 140 * mm, "已贴"))
    pdf.setFont(font, 10)
    for column_x, title in columns:
        pdf.drawString(column_x, y, title)
    for index, device in enumerate(page["devices"], start=1):
        y -= row_height
        if y < 20 * mm:                      # 一组超过一页的部分接着下一页写（标签页会另起，不混排）
            pdf.showPage()
            pdf.setFont(font, 10)
            y = (layout.page_height - 25) * mm
        pdf.drawString(columns[0][0], y, str(index))
        pdf.drawString(columns[1][0], y, device["code"])
        name, size = _fit_text(device["name"] or "", font, 10, 7, 76 * mm)
        pdf.setFont(font, size)
        pdf.drawString(columns[2][0], y, name)
        pdf.setFont(font, 10)
        pdf.rect(columns[3][0] + 1 * mm, y - 1 * mm, 4 * mm, 4 * mm, stroke=1, fill=0)


def _draw_cover(pdf, layout, page, printed_on):
    """热敏纸分隔签：组名 + 张数 + 编号范围，夹在每组标签前面。"""
    font = _font()
    division, team = page["group"]
    width = layout.page_width * mm - 2 * LABEL_PADDING
    _draw_crop_box(pdf, 0, 0, layout.page_width * mm, layout.page_height * mm)
    lines = ((division, 11), (team, 11), (f"共 {len(page['devices'])} 张", 9),
             (f"{page['devices'][0]['code']} 至 {page['devices'][-1]['code']}", 7.5), (f"打印于 {printed_on}", 7))
    y = layout.page_height * mm - LABEL_PADDING
    for text, size in lines:
        text, size = _fit_text(text, font, size, 6, width)
        y -= size * COVER_LINE_RATIO
        pdf.setFont(font, size)
        pdf.drawString(LABEL_PADDING, y, text)


def render_labels_pdf(devices, layout_key, fill_url_of, skip_cells=0, checklist=True, printed_at=None):
    """生成标签 PDF，返回字节。fill_url_of(设备) 给出该设备二维码里写的采集端填表地址。

    devices 为空时调用方应先拦下（页面提示「没有可打印的设备」），这里不生成空白 PDF。
    """
    layout = LAYOUTS[layout_key]
    printed_on = (printed_at or factory_now()).strftime("%Y-%m-%d")  # 厂区时区（显式），不取本机时区
    buffer = io.BytesIO()
    pdf = canvas.Canvas(buffer, pagesize=(layout.page_width * mm, layout.page_height * mm), pageCompression=1)
    pdf.setTitle("设备点检二维码标签")
    group_sizes = {group: len(rows) for group, rows in group_devices(devices)}
    for page in plan_pages(devices, layout, skip_cells, checklist):
        if page["kind"] == PAGE_CHECKLIST:
            _draw_checklist(pdf, layout, page, printed_on)
        elif page["kind"] == PAGE_COVER:
            _draw_cover(pdf, layout, page, printed_on)
        else:
            if layout.sheet:
                _draw_sheet_header(pdf, layout, page, group_sizes[page["group"]], printed_on)
            for slot, device in enumerate(page["devices"], start=page["skip"]):
                column, row = slot % layout.columns, slot // layout.columns
                x = (layout.margin_left + column * (layout.label_width + layout.gap_x)) * mm
                y = (layout.page_height - layout.margin_top - (row + 1) * layout.label_height - row * layout.gap_y) * mm
                _draw_label(pdf, device, fill_url_of(device), x, y, layout)
        pdf.showPage()
    pdf.save()
    return buffer.getvalue()
