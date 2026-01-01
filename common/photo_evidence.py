# -*- coding: utf-8 -*-
"""照片证据：图片格式识别、文件指纹（SHA-256 + 感知哈希）、EXIF 拍摄时间提取。

在双端架构里的位置：
  - 采集端用 detect_image_format 判断上传的是不是图片（不是图片当场提示重选，不进包）；
  - 主系统导入时用指纹与 EXIF 做事后校验（需求§2 第②③层），本模块只负责「算」，判定与标红在 main/ferry_import.py。

工单 #8 第 5 条（异常图片降级）：
  - 苹果手机默认存 HEIC/HEIF，部分安卓新机存 HEIF/AVIF，多摄相机的 JPEG 会被识别成 MPO——这些都要认得。
    HEIC/HEIF 解码靠可选依赖 pillow-heif（requirements.txt 已列）；没装或解不开时，仍按文件头（ftyp 品牌）
    认出「这是 HEIC/AVIF 照片」，照收、原样落盘，只是不能解码；
  - 「认得格式」与「能解码」分开：detect_image_format 只回答前者（采集端据此收图，不卡操作者）；
    can_decode 回答后者，主系统照片处理任务据此决定是做压缩/指纹，还是降级为「格式待人工核查」。
"""
import hashlib
import io
from datetime import datetime

from PIL import Image, UnidentifiedImageError

from common.business_calendar import FACTORY_TIMEZONE

try:  # HEIC/HEIF 解码器（可选依赖）：装了就注册进 Pillow，Image.open 即可直接打开苹果手机照片
    import pillow_heif
    pillow_heif.register_heif_opener()
    HEIF_DECODER_AVAILABLE = True
except ImportError:  # 没装也不影响收图：按文件头认出 HEIC 照收原样落盘，主系统标「格式待人工核查」
    HEIF_DECODER_AVAILABLE = False

# Pillow 能识别的格式 → 存盘扩展名与浏览器 MIME 类型。只接收这几种常见照片格式。
SUPPORTED_IMAGE_FORMATS = {
    "JPEG": ("jpg", "image/jpeg"),
    "MPO": ("jpg", "image/jpeg"),     # 多摄手机/相机的 JPEG（内含多帧），本质就是 JPEG（工单 #8 第 5 条）
    "PNG": ("png", "image/png"),
    "WEBP": ("webp", "image/webp"),
    "HEIF": ("heic", "image/heic"),   # 苹果手机默认格式；解码需 pillow-heif（工单 #8 第 5 条）
    "AVIF": ("avif", "image/avif"),   # 部分安卓新机的格式
}

# ISO 基础媒体文件（HEIC/HEIF/AVIF 共用的容器）：第 5–8 字节是 b"ftyp"，第 9–12 字节是主品牌。
# 品牌取值见 ISO/IEC 23008-12（HEIF）与 AV1 Image File Format 规范。
_CONTAINER_TYPE_BOX = b"ftyp"
_HEIF_BRANDS = {b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1"}
_AVIF_BRANDS = {b"avif", b"avis"}

# 存盘扩展名为 bin：文件头认不出是什么格式的图片，主系统原样落盘待人工核查（工单 #8 第 5 条：绝不丢、绝不卡）
UNKNOWN_IMAGE_EXTENSION = "bin"
# 浏览器能直接显示的扩展名；其余（heic、avif、bin）查看原图时按附件下载
BROWSER_VIEWABLE_EXTENSIONS = ("jpg", "png", "webp")
# 扩展名 → MIME（查看照片的页面与接口共用）
MIME_BY_EXTENSION = {extension: mime for extension, mime in SUPPORTED_IMAGE_FORMATS.values()}
MIME_BY_EXTENSION[UNKNOWN_IMAGE_EXTENSION] = "application/octet-stream"

# EXIF 标签号（EXIF 2.3 标准）：拍摄时间优先取「原始拍摄时间」，其次「数字化时间」，最后取文件修改时间。
_EXIF_IFD_POINTER = 0x8769
_EXIF_DATETIME_ORIGINAL = 36867
_EXIF_DATETIME_DIGITIZED = 36868
_EXIF_DATETIME = 306

# 感知哈希的采样边长：缩成 8×8 灰度图，得到 64 位指纹。
_AVERAGE_HASH_SIZE = 8


# Pillow 打开/解码图片时可能抛出的异常：格式不认识、文件残缺、结构错乱、像素数超过防炸弹上限等
_DECODE_ERRORS = (UnidentifiedImageError, OSError, SyntaxError, ValueError, Image.DecompressionBombError)


def sniff_container_format(data: bytes):
    """只看文件头认 HEIC/HEIF/AVIF（不解码）：返回 (扩展名, MIME)，认不出返回 None。

    解码器没装或版本太旧时 Pillow 打不开这些照片，但它们确实是照片——靠文件头认出来，照收不卡操作者。
    """
    if len(data) < 12 or data[4:8] != _CONTAINER_TYPE_BOX:
        return None
    brand = data[8:12]
    if brand in _HEIF_BRANDS:
        return SUPPORTED_IMAGE_FORMATS["HEIF"]
    if brand in _AVIF_BRANDS:
        return SUPPORTED_IMAGE_FORMATS["AVIF"]
    return None


def detect_image_format(data: bytes):
    """返回 (扩展名, MIME)；不是认得的照片格式返回 None。

    先让 Pillow 做结构校验（不解码全图）；Pillow 打不开的，再按文件头认 HEIC/AVIF（工单 #8 第 5 条）。
    「认得」不等于「能解码」，能否解码见 can_decode。
    """
    try:
        with Image.open(io.BytesIO(data)) as image:
            image_format = image.format
            image.verify()  # 只做结构校验，不解码全图
    except _DECODE_ERRORS:
        return sniff_container_format(data)
    return SUPPORTED_IMAGE_FORMATS.get(image_format) or sniff_container_format(data)


def can_decode(data: bytes) -> bool:
    """能否把整张图真正解码出来（压缩副本、感知哈希都要解码）。

    解码器缺失、文件残缺、像素数超过 Pillow 防炸弹上限的都返回 False——主系统据此降级为「格式待人工核查」，
    不让照片处理任务反复失败卡住队列（工单 #8 第 5 条）。
    """
    try:
        with Image.open(io.BytesIO(data)) as image:
            image.load()
    except _DECODE_ERRORS:
        return False
    return True


def sha256_hex(data: bytes) -> str:
    """文件哈希：同一个文件原样重复上传必然相同（需求§2 第③层）。"""
    return hashlib.sha256(data).hexdigest()


def average_hash_hex(data: bytes) -> str:
    """感知哈希（均值哈希）：缩放、轻度压缩、转码后的同一张照片仍高度相似（需求§2 第③层）。

    算法：缩成 8×8 灰度，每个像素与均值比较得 1 位，共 64 位，输出 16 位十六进制。解析失败返回空串。
    注意：均值哈希很粗，同一角度、同一光线下拍的不同照片也可能相近，阈值须用真实铭牌照标定（见评审报告「风险」）。
    """
    try:
        with Image.open(io.BytesIO(data)) as image:
            small = image.convert("L").resize((_AVERAGE_HASH_SIZE, _AVERAGE_HASH_SIZE))
            pixels = list(small.getdata())
    except _DECODE_ERRORS:
        return ""
    mean = sum(pixels) / len(pixels)
    bits = "".join("1" if pixel >= mean else "0" for pixel in pixels)
    return f"{int(bits, 2):016x}"


def hash_distance(hash_a: str, hash_b: str):
    """两个感知哈希的汉明距离（不同位数）；任一为空返回 None 表示无法比较。"""
    if not hash_a or not hash_b:
        return None
    return bin(int(hash_a, 16) ^ int(hash_b, 16)).count("1")


def exif_taken_at(data: bytes):
    """提取 EXIF 拍摄时间，按厂内时区理解（手机相机写的是本地墙上时间）；没有返回 None。

    现实情况（需求§2）：系统相册选择器常把照片转码并抹掉 EXIF，所以「没有 EXIF」是常态，
    只影响证据等级（中），不算异常。
    """
    try:
        with Image.open(io.BytesIO(data)) as image:
            exif = image.getexif()
            raw = None
            if exif:
                try:
                    detail = exif.get_ifd(_EXIF_IFD_POINTER)
                    raw = detail.get(_EXIF_DATETIME_ORIGINAL) or detail.get(_EXIF_DATETIME_DIGITIZED)
                except (KeyError, ValueError, OSError):
                    raw = None
                raw = raw or exif.get(_EXIF_DATETIME)
    except _DECODE_ERRORS:
        return None
    if not raw:
        return None
    try:
        return datetime.strptime(str(raw).strip().rstrip("\x00"), "%Y:%m:%d %H:%M:%S").replace(tzinfo=FACTORY_TIMEZONE)
    except ValueError:
        return None
