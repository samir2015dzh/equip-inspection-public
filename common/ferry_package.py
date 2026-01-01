# -*- coding: utf-8 -*-
"""摆渡包格式：采集端与主系统之间唯一的数据交换形式（需求「推进方式」：投递加密包文件 → 对侧导入）。

在双端架构里的位置：
  - 外 → 内（batch / heartbeat）：采集端生成，模拟摆渡搬到主系统 inbox，主系统校验后导入。
    工单 #8 起一个 batch 包装多条记录（点检提交、免检申报），按体积/条数双阈值切分（collector/worker.py）；
    每条记录带全局唯一的 submission_uuid，主系统按它逐条去重（同包重投、打包重跑都不会重复入账）。
    heartbeat 是采集端定时投递的心跳包（没有点检数据也发），主系统据此判断摆渡链路是否中断、比对双端时钟。
    工单 #8 之前的单条包（submission / exception）仍然认，旧包晚到照常导入。
  - 内 → 外（config）：主系统生成配置包（白名单五类数据，见 main/config_publish.py），搬到采集端 config-inbox。
  两个方向用同一种包格式、同一套校验；正式部署时把模拟摆渡换成厂里真实通道，本格式不变。

包文件结构（二进制，三段）：
  第 1 行：魔数 b"EIPKG/1"，用于一眼识别格式与版本；
  第 2 行：包头 JSON（明文）：pkg_id、kind、created_at、body_length、body_sha256；
  其余：包体 = Fernet 密文，明文为 {"pkg_id": ..., "kind": ..., "payload": {...}}。

导入端按顺序做四道检查，任何一道不过就整包拒收（不部分导入），由调用方把包移入隔离区并留记录：
  ① 魔数与包头格式；② 包体长度与 SHA-256 校验和（检出传输截断、磁盘损坏等无意损坏）；
  ③ Fernet 解密（自带 HMAC-SHA256 认证，检出蓄意篡改与密钥不符——校验和可被篡改者重算，认证码不能）；
  ④ 密文内的 pkg_id/kind 与包头、文件名一致（防止把别的包体换进来或改名重放）。

加密强度说明：Fernet + 口令派生密钥是【演示级】，只为原型模拟摆渡；正式版要换成非对称密封信箱
（外网只有公钥、私钥只在内网），属另立工单的范围，本模块不做、也不声称能过保密认定。
"""
import base64
import hashlib
import json
import os
import shutil
import uuid
from datetime import datetime, timezone

from cryptography.fernet import Fernet, InvalidToken

PACKAGE_MAGIC = b"EIPKG/1"
PACKAGE_SUFFIX = ".pkg"
# 写入过程中的临时后缀：摆渡程序和导入端只认 .pkg，看不到写了一半的文件。
PARTIAL_SUFFIX = ".part"

# 包种类与流向
KIND_SUBMISSION = "submission"  # 外→内：一次点检提交（含照片）。工单 #8 起只作 batch 包里的记录种类，旧单条包仍认
KIND_EXCEPTION = "exception"    # 外→内：班次免检申报。同上
KIND_SUPPLEMENT = "supplement"  # 外→内：追加异常补充上报（工单 #9 第 2 条，非原终端）。只作 batch 包里的记录种类
KIND_BATCH = "batch"            # 外→内：一批记录（工单 #8 第 5 条切分封包；第 3 条逐条 submission_uuid 幂等）
KIND_HEARTBEAT = "heartbeat"    # 外→内：采集端心跳（工单 #8 第 4 条）
KIND_CONFIG = "config"          # 内→外：采集端配置（白名单五类数据）
KNOWN_KINDS = (KIND_SUBMISSION, KIND_EXCEPTION, KIND_BATCH, KIND_HEARTBEAT, KIND_CONFIG)
# 外→内方向的包种类（主系统收件只认这些）与 batch 包里的记录种类
INBOUND_KINDS = (KIND_SUBMISSION, KIND_EXCEPTION, KIND_BATCH, KIND_HEARTBEAT)
RECORD_KINDS = (KIND_SUBMISSION, KIND_EXCEPTION, KIND_SUPPLEMENT)

# 单包上限：一次提交带铭牌照 + 若干故障照片，手机原图单张通常 3–10 MB，
# base64 后膨胀约 1.34 倍；上限留足 120 MB，超过的包视为异常直接拒收，防止撑爆导入端内存。
MAX_PACKAGE_BYTES = 120 * 1024 * 1024

# 口令派生密钥时的固定前缀，避免同一口令在别处复用时得到同一把密钥。
_KEY_DERIVATION_CONTEXT = b"equip-inspection/ferry-package/v1:"


class PackageRejected(Exception):
    """包未通过校验。reason 是给设备员/管理员看的中文原因。"""

    def __init__(self, reason: str):
        super().__init__(reason)
        self.reason = reason


def qr_token_digest(token: str) -> str:
    """设备二维码令牌的摘要（SHA-256 十六进制）。工单 #6：配置包里的「已作废令牌」清单只给摘要，
    主系统令牌留痕表也只存摘要——两端必须用同一个算法，所以放在双端共用的包格式模块里。"""
    return hashlib.sha256(token.encode("utf-8")).hexdigest()


def read_passphrase_from_env() -> str:
    """读取两端共享的摆渡口令（环境变量 FERRY_PASSPHRASE）。

    不设默认值：v0 曾把默认口令写死在代码里，等于任何人都能伪造包。演示环境由 docker-compose / 启动脚本显式给出。
    """
    passphrase = os.environ.get("FERRY_PASSPHRASE", "")
    if not passphrase:
        raise RuntimeError("未设置环境变量 FERRY_PASSPHRASE（采集端与主系统共享的摆渡口令）")
    return passphrase


def _fernet(passphrase: str) -> Fernet:
    key = base64.urlsafe_b64encode(hashlib.sha256(_KEY_DERIVATION_CONTEXT + passphrase.encode("utf-8")).digest())
    return Fernet(key)


def package_filename(created_at: datetime, kind: str, pkg_id: str) -> str:
    """文件名以 UTC 创建时间开头，按文件名排序即按生成先后排序。

    v0 用随机 uuid 命名，导入顺序随机，会出现「第 2 版先于第 1 版导入、第 1 版反把第 2 版顶掉」的错乱。
    """
    stamp = created_at.astimezone(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    return f"{stamp}_{kind}_{pkg_id}{PACKAGE_SUFFIX}"


def new_package_id() -> str:
    """包编号：128 位随机数的十六进制。"""
    return uuid.uuid4().hex


def new_submission_uuid() -> str:
    """记录的全局唯一编号（工单 #8 第 3 条）：采集端收下一条提交/申报时生成，跟着记录走完全程，
    与它被封进哪个包无关。主系统按它强幂等去重。128 位随机数的十六进制。"""
    return uuid.uuid4().hex


def build_package(kind: str, payload: dict, passphrase: str, created_at: datetime = None, pkg_id: str = None):
    """把 payload 封成摆渡包，返回 (pkg_id, 文件名, 包字节)。

    pkg_id、created_at 可由调用方指定：采集端在收下提交时就定好包编号（本机记录与之对应），
    并以服务器收到时刻作为包的生成时刻——后台稍后才打包，文件名里的时间仍是收到时间，导入顺序不受排队影响。
    """
    if kind not in KNOWN_KINDS:
        raise ValueError(f"未知包种类 {kind}")
    created_at = created_at or datetime.now(timezone.utc)
    pkg_id = pkg_id or new_package_id()
    plaintext = json.dumps({"pkg_id": pkg_id, "kind": kind, "payload": payload},
                           ensure_ascii=False).encode("utf-8")
    body = _fernet(passphrase).encrypt(plaintext)
    header = {
        "pkg_id": pkg_id,
        "kind": kind,
        "created_at": created_at.astimezone(timezone.utc).isoformat(),
        "body_length": len(body),
        "body_sha256": hashlib.sha256(body).hexdigest(),
    }
    data = PACKAGE_MAGIC + b"\n" + json.dumps(header, ensure_ascii=False).encode("utf-8") + b"\n" + body
    return pkg_id, package_filename(created_at, kind, pkg_id), data


def write_package_atomically(directory: str, filename: str, data: bytes) -> str:
    """先写 .part 临时文件再改名为 .pkg：改名是原子操作，摆渡程序不会搬走写了一半的包。"""
    os.makedirs(directory, exist_ok=True)
    final_path = os.path.join(directory, filename)
    partial_path = final_path + PARTIAL_SUFFIX
    with open(partial_path, "wb") as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(partial_path, final_path)
    return final_path


def open_package(filename: str, data: bytes, passphrase: str, expected_kinds=KNOWN_KINDS):
    """校验并解开一个摆渡包，返回 (包头 dict, payload dict)；任何一道检查不过抛 PackageRejected。"""
    if len(data) > MAX_PACKAGE_BYTES:
        raise PackageRejected(f"包大小 {len(data)} 字节超过上限 {MAX_PACKAGE_BYTES}")
    # ① 魔数与包头
    parts = data.split(b"\n", 2)
    if len(parts) != 3 or parts[0] != PACKAGE_MAGIC:
        raise PackageRejected("不是本系统的摆渡包（魔数不符或结构残缺）")
    try:
        header = json.loads(parts[1].decode("utf-8"))
        pkg_id, kind = str(header["pkg_id"]), str(header["kind"])
        declared_length, declared_sha256 = int(header["body_length"]), header["body_sha256"]
    except (ValueError, KeyError, TypeError, AttributeError):
        raise PackageRejected("包头无法解析或缺字段")
    if kind not in expected_kinds:
        raise PackageRejected(f"包种类 {kind} 不该出现在这个方向的通道里")
    body = parts[2]
    # ② 长度与校验和：检出截断、位翻转等无意损坏
    if len(body) != declared_length:
        raise PackageRejected(f"包体长度 {len(body)} 与包头声明 {declared_length} 不符（传输截断或损坏）")
    if hashlib.sha256(body).hexdigest() != declared_sha256:
        raise PackageRejected("包体 SHA-256 校验和不符（内容被改动或损坏）")
    # ③ 认证解密：检出蓄意篡改（篡改者可以重算校验和，但算不出认证码）与口令不一致
    try:
        inner = json.loads(_fernet(passphrase).decrypt(body).decode("utf-8"))
    except InvalidToken:
        raise PackageRejected("解密认证失败（包被篡改，或两端摆渡口令不一致）")
    except ValueError:
        raise PackageRejected("解密后内容不是合法 JSON")
    # ④ 内外一致：密文里的 pkg_id/kind 必须与包头、文件名一致
    if not isinstance(inner, dict):
        raise PackageRejected("解密后内容结构不对")
    if inner.get("pkg_id") != pkg_id or inner.get("kind") != kind:
        raise PackageRejected("密文内的包编号/种类与包头不一致（包头被替换）")
    if not filename.endswith(f"_{kind}_{pkg_id}{PACKAGE_SUFFIX}"):
        raise PackageRejected("文件名与包编号不一致（包被改名）")
    payload = inner.get("payload")
    if not isinstance(payload, dict):
        raise PackageRejected("包内缺少数据主体")
    return header, payload


def list_ready_packages(directory: str):
    """列出目录里已写完整的 .pkg 文件名（按文件名即生成时间排序）。"""
    if not os.path.isdir(directory):
        return []
    return sorted(name for name in os.listdir(directory) if name.endswith(PACKAGE_SUFFIX))


def archive_package(path: str, directory: str, filename: str) -> bool:
    """把处理完的包从收件目录移到归档/隔离目录，成功返回 True。

    收件目录（摆渡卷）与数据目录常在不同的卷/磁盘上（docker-compose 里就是两个命名卷），
    os.replace 跨卷会失败，所以用 shutil.move（跨卷时自动改为复制后删除）。
    移动失败只打日志、不抛异常，避免一个包卡住同一轮里后面所有的包；导入端靠包编号去重，下一轮不会重复导入。
    """
    try:
        os.makedirs(directory, exist_ok=True)
        shutil.move(path, os.path.join(directory, filename))
        return True
    except OSError as error:
        print(f"[摆渡包] 归档 {filename} 失败：{error}", flush=True)
        return False
