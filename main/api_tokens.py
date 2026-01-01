# -*- coding: utf-8 -*-
"""对外只读 API 的令牌、作用域、调用审计与短时效照片签名链接（主系统，内网；工单 #5 第 3、6 条）。

在双端架构里的位置：只在内网主系统。以后信息技术部或其他系统要取日报/月报、明细与通知，走 /api/v1/ 只读接口
（main/api_v1.py），凭本模块签发的 API 令牌鉴权；管理员在后台「API 令牌」页（main/views_admin.py）签发与吊销。

令牌规则（项目方 2026-12-11 定；安全补强来自 安全评审 P2-15）：
  - 只读：令牌只能调 /api/v1/ 下的 GET 接口，拿它访问任何页面或写操作都无效（页面只认 Authelia 身份）；
  - 作用域：每个令牌绑定①事业部范围（若干事业部，或明确勾选「全厂」）②接口集（报表 / 明细 / 清单 / 基础数据 /
    通知 / 照片链接，见 ENDPOINT_SETS），越界一律 403；
  - 有效期：签发时必须给有效期（默认 API_TOKEN_DEFAULT_DAYS 天，最长 API_TOKEN_MAX_DAYS 天），过期即失效；
  - 吊销：单个令牌一键吊销，另有「全部吊销」应急按钮；每次调用都重新查库，吊销立即生效；
  - 库里只存令牌的 SHA-256 摘要，明文只在签发当场显示一次，丢了只能吊销重发；
  - 调用审计：每次调用（含被拒的）写 api_access_log：哪个令牌、何时、调了哪个接口与参数、结果状态、返回条数；
    签发/吊销令牌本身写后台操作留痕 audit_log。
  - 照片：API 默认不返回照片，只给统计；令牌带「照片链接」接口集时，明细里附短时效签名链接（默认 5 分钟），
    链接只给压缩工作副本、永不给原图，且到期、令牌吊销/过期、照片不在令牌事业部范围内都打不开。

时间口径：令牌签发/过期时刻按厂区时间存（与后台其他时刻一致，带时区偏移）；审计表与限流计数用 UTC 毫秒时刻，
字符串可直接比较先后，与本机时区无关。
"""
import hashlib
import hmac
import json
import os
import secrets
import time
from datetime import datetime, timedelta, timezone

from common.business_calendar import factory_now
from main.database import now_text, record_audit

# 接口集：令牌按这些分组授权（工单 #5 第 6 条「可限定接口集」）。键写进令牌，值是页面上显示的说明。
ENDPOINT_SET_REPORTS = "reports"
ENDPOINT_SET_RECORDS = "records"
ENDPOINT_SET_LISTS = "lists"
ENDPOINT_SET_MASTER = "master"
ENDPOINT_SET_NOTIFICATIONS = "notifications"
ENDPOINT_SET_PHOTO_LINKS = "photo_links"
ENDPOINT_SETS = {
    ENDPOINT_SET_REPORTS: "报表：日报/周报/月报汇总、完成情况统计",
    ENDPOINT_SET_RECORDS: "明细：点检记录（逐项结果）",
    ENDPOINT_SET_LISTS: "清单：异常事件、标红待复核、免检与事后补报",
    ENDPOINT_SET_MASTER: "基础数据：设备、班组",
    ENDPOINT_SET_NOTIFICATIONS: "通知拉取与当前告警",
    ENDPOINT_SET_PHOTO_LINKS: "照片短时效签名链接（只给压缩副本，不给原图；默认不勾）",
}

# 令牌有效期（天）：签发时默认 90 天，最长 365 天，均可用环境变量调整。不提供「永不过期」。
API_TOKEN_DEFAULT_DAYS = int(os.environ.get("API_TOKEN_DEFAULT_DAYS", "90"))
API_TOKEN_MAX_DAYS = int(os.environ.get("API_TOKEN_MAX_DAYS", "365"))
# 照片签名链接有效秒数（默认 5 分钟）：够对方系统拿到链接后立即下载，过时作废，链接被转发也很快失效。
API_PHOTO_LINK_SECONDS = int(os.environ.get("API_PHOTO_LINK_SECONDS", "300"))

# 令牌明文前缀：一眼认出是本系统的只读 API 令牌（便于泄露排查），后接 43 位随机字符（32 字节熵）。
TOKEN_PREFIX = "eia_"
# 页面上显示的令牌识别片段长度：前缀 + 前 6 位，够人工核对，不足以还原令牌。
TOKEN_HINT_CHARS = len(TOKEN_PREFIX) + 6
# 令牌用途名（对接哪个系统）的最大字数（#5 评审小项，随工单 #6 补注）：用途名在令牌清单页、调用审计页与操作留痕里
# 整行显示，100 字足够写清「哪个部门的哪个系统 + 联系人」；再长就会把清单页与审计行撑乱，且用途名不该承载长篇说明。
# 页面输入框用同一上限（maxlength），超出部分服务端截断，不报错。
API_TOKEN_NAME_MAX_CHARS = 100

# 表结构（api_tokens 令牌、api_access_log 调用审计）在 main/database.py 的 SCHEMA 里，与其他表放在一起。


class TokenRejected(Exception):
    """令牌无效：code 给机器看（写进错误应答），message 给人看。"""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


def token_digest(plain):
    return hashlib.sha256(plain.encode("utf-8")).hexdigest()


def utc_text(moment=None):
    """审计表用的 UTC 毫秒时刻文本。"""
    return (moment or datetime.now(timezone.utc)).astimezone(timezone.utc).isoformat(timespec="milliseconds")


# ---------------------------------------------------------------- 签发与吊销（后台「API 令牌」页调用）

def issue_token(connection, name, divisions, endpoint_sets, valid_days, actor):
    """签发一个令牌，返回 (令牌 id, 明文)。明文只在此刻返回一次，调用方当场展示给管理员，不得存放。

    divisions：事业部名列表；传 None 表示全厂（页面上必须显式勾选「全厂」才会传 None，不会因为漏选而变成全厂）。
    endpoint_sets：至少一个，取值见 ENDPOINT_SETS。valid_days：1 至 API_TOKEN_MAX_DAYS。调用方负责提交事务。
    """
    name = (name or "").strip()[:API_TOKEN_NAME_MAX_CHARS]
    if not name:
        raise ValueError("请写明令牌用途（对接哪个系统）")
    if divisions is not None:
        divisions = sorted({division.strip() for division in divisions if division and division.strip()})
        if not divisions:
            raise ValueError("请至少选择一个事业部，或明确勾选「全厂」")
    endpoint_sets = sorted({key for key in endpoint_sets if key in ENDPOINT_SETS})
    if not endpoint_sets:
        raise ValueError("请至少选择一个接口集")
    if not 1 <= valid_days <= API_TOKEN_MAX_DAYS:
        raise ValueError(f"有效期须在 1 至 {API_TOKEN_MAX_DAYS} 天之间")
    plain = TOKEN_PREFIX + secrets.token_urlsafe(32)
    expires_at = (factory_now() + timedelta(days=valid_days)).isoformat(timespec="seconds")
    cursor = connection.execute(
        "INSERT INTO api_tokens(name, token_hash, token_hint, divisions_json, endpoint_sets_json, created_by, created_at,"
        " expires_at) VALUES (?,?,?,?,?,?,?,?)",
        (name, token_digest(plain), plain[:TOKEN_HINT_CHARS], json.dumps(divisions, ensure_ascii=False),
         json.dumps(endpoint_sets), actor, now_text(), expires_at))
    scope_text = "全厂" if divisions is None else "、".join(divisions)
    record_audit(connection, actor, "签发 API 令牌",
                 f"#{cursor.lastrowid}「{name}」；事业部：{scope_text}；接口集：{'、'.join(endpoint_sets)}；"
                 f"有效期 {valid_days} 天（至 {expires_at[:16].replace('T', ' ')}）")
    return cursor.lastrowid, plain


def revoke_token(connection, token_id, actor, reason):
    """吊销一个令牌（立即生效）。已吊销的不重复处理。返回是否吊销了。调用方负责提交事务。"""
    cursor = connection.execute("UPDATE api_tokens SET revoked_by=?, revoked_at=?, revoke_reason=? "
                                "WHERE id=? AND revoked_at IS NULL", (actor, now_text(), reason, token_id))
    if cursor.rowcount:
        record_audit(connection, actor, "吊销 API 令牌", f"#{token_id}：{reason}")
    return cursor.rowcount > 0


def revoke_all_tokens(connection, actor, reason):
    """应急：吊销全部未吊销的令牌（如怀疑令牌泄露）。返回吊销个数。调用方负责提交事务。"""
    cursor = connection.execute("UPDATE api_tokens SET revoked_by=?, revoked_at=?, revoke_reason=? "
                                "WHERE revoked_at IS NULL", (actor, now_text(), reason))
    record_audit(connection, actor, "吊销全部 API 令牌", f"共 {cursor.rowcount} 个：{reason}")
    return cursor.rowcount


def token_status(row, now=None):
    """令牌当前状态的文字：有效 / 已过期 / 已吊销。"""
    if row["revoked_at"]:
        return "已吊销"
    if datetime.fromisoformat(row["expires_at"]) <= (now or factory_now()):
        return "已过期"
    return "有效"


def token_scope(row):
    """(事业部元组或 None=全厂, 接口集集合)。"""
    divisions = json.loads(row["divisions_json"])
    return (None if divisions is None else tuple(divisions)), set(json.loads(row["endpoint_sets_json"]))


# ---------------------------------------------------------------- 校验（每次 API 调用）

def verify_token(connection, plain):
    """按明文找令牌并确认可用，返回令牌行；不可用抛 TokenRejected。每次调用都查库，吊销立即生效。"""
    if not plain:
        raise TokenRejected("token_missing", "未带 API 令牌：请在请求头写 Authorization: Bearer <令牌>")
    row = connection.execute("SELECT * FROM api_tokens WHERE token_hash=?", (token_digest(plain),)).fetchone()
    if row is None:
        raise TokenRejected("token_invalid", "API 令牌无效")
    status = token_status(row)
    if status == "已吊销":
        raise TokenRejected("token_revoked", "API 令牌已吊销")
    if status == "已过期":
        raise TokenRejected("token_expired", "API 令牌已过期，请联系管理员重新签发")
    return row


def find_usable_token(connection, token_id):
    """按编号取令牌并确认仍可用（照片签名链接打开时复查用），不可用返回 None。"""
    row = connection.execute("SELECT * FROM api_tokens WHERE id=?", (token_id,)).fetchone()
    return row if row is not None and token_status(row) == "有效" else None


# ---------------------------------------------------------------- 调用审计与限流

def record_call(connection, token_row, remote_addr, method, path, query, status, result_count, duration_ms, note=""):
    """写一行 API 调用审计。调用方负责提交事务。"""
    connection.execute(
        "INSERT INTO api_access_log(ts, token_id, token_name, remote_addr, method, path, query, status, result_count,"
        " duration_ms, note) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        (utc_text(), token_row["id"] if token_row else None, token_row["name"] if token_row else None, remote_addr,
         method, path[:200], (query or "")[:500], status, result_count, duration_ms, (note or "")[:200]))


def calls_in_last_minute(connection, token_id=None):
    """最近 60 秒内被受理的调用数（被限流拒绝的 429 不计，免得被拒的重试把计数越推越高）。
    给 token_id 数单个令牌的；不给数所有令牌合计的（全局闸）。"""
    since = utc_text(datetime.now(timezone.utc) - timedelta(seconds=60))
    if token_id is None:
        sql, args = "SELECT COUNT(*) AS n FROM api_access_log WHERE ts>=? AND token_id IS NOT NULL AND status!=429", (since,)
    else:
        sql, args = "SELECT COUNT(*) AS n FROM api_access_log WHERE token_id=? AND ts>=? AND status!=429", (token_id, since)
    return connection.execute(sql, args).fetchone()["n"]


# ---------------------------------------------------------------- 照片短时效签名链接

def sign_photo_link(secret_key, token_id, photo_name, expires_unix):
    """签名 = HMAC-SHA256(主系统会话密钥, 「令牌编号|照片名|到期时刻」)。照片名、到期时刻、令牌任何一项被改都对不上。"""
    message = f"{token_id}|{photo_name}|{expires_unix}".encode("utf-8")
    return hmac.new(secret_key.encode("utf-8"), message, hashlib.sha256).hexdigest()


def photo_link_query(secret_key, token_id, photo_name):
    """生成签名链接的查询参数 (dict, 到期 UTC 时刻文本)。"""
    expires_unix = int(time.time()) + API_PHOTO_LINK_SECONDS
    return ({"t": token_id, "e": expires_unix, "s": sign_photo_link(secret_key, token_id, photo_name, expires_unix)},
            utc_text(datetime.fromtimestamp(expires_unix, timezone.utc)))


def check_photo_signature(secret_key, token_id, photo_name, expires_unix, signature):
    """签名对得上且没过期返回 True。"""
    if expires_unix < int(time.time()):
        return False
    expected = sign_photo_link(secret_key, token_id, photo_name, expires_unix)
    return hmac.compare_digest(expected, signature or "")
