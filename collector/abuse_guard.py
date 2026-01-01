# -*- coding: utf-8 -*-
"""采集端防滥用：服务端限流、上传上限、分级滑块验证与留痕（工单 #9 第 1 条）。

在双端架构里的位置：
    手机 ─扫码→【采集端网页（collector/app.py）── 每次打开/提交先过本模块】─摆渡包→ 主系统
采集端在外网、操作者没有账号（需求§3），任何拿到（或猜）二维码链接的人都能访问。本模块管两件事：
  1. 硬约束——服务端限流与上传上限（脚本灌爆磁盘、堵死摆渡队列的真正防线）：
       - 单令牌每小时最多收下 TOKEN_RECORDS_PER_HOUR 条记录（点检提交、补充上报、免检申报都算），
         最多收下 TOKEN_PHOTOS_PER_HOUR 张照片；超限当场明确提示「几点以后可再交」并留痕，这次内容不收；
       - 单张照片上限 MAX_PHOTO_BYTES、单次提交总大小上限 MAX_FORM_BYTES（超限当场提示并留痕）。
     「收下」才计数：只有真正落盘入库的记录占磁盘与摆渡队列；填错被当场退回的不算，免得操作者改几次就被限住。
  2. 抬高成本——分级触发的滑块验证（项目方 2026-12-11 定，二轮评审修正维度）：
       - 主维度「同 IP + 同设备令牌」：单台设备正常 10 分钟只提交 1–2 次。同一 IP 下同一令牌在窗口内已收下
         SLIDER_IP_TOKEN_RECORDS 条（默认 2 条，即第 3 次起）再提交、或反复打开填表页达 SLIDER_IP_TOKEN_OPENS 次，
         须先过滑块；
       - 纯 IP 维度只针对「短时间跨大量不同令牌高频遍历」：同一 IP 在窗口内打开/提交过的不同令牌数达
         SLIDER_IP_DISTINCT_TOKENS（默认 600），或扫了 SLIDER_IP_UNKNOWN_TOKENS 个（默认 30）根本不存在的令牌，
         该 IP 之后的访问须先过滑块。默认值避开车间共享出口 / 运营商 NAT 下 300 人集中交班的正常峰值
         （300 人各扫自己那台 = 同一出口 300 个不同令牌，取 2 倍余量；压测脚本 scripts/load_test.py 统计误触发次数，
         压测口径下必须为 0）；作废的旧标签回 410、有明确提示，不算「不存在的令牌」。
     滑块是自研组件（不引第三方验证码服务：保密与外网依赖都不允许）：服务器出题（缺口位置随机）、手机拖动、
     服务器核对落点与拖动轨迹，通过后发一个短时有效的通过凭证（Cookie）。定位要说清：滑块只抬高脚本批量滥用的
     成本（脚本要多解一道题、多带一串轨迹），挡不住专门针对它写的脚本；真正的硬约束仍是上面第 1 条的服务端限流，
     两者叠加。

阈值全部可用环境变量配置（见 README「配置项」）。计数用采集端本机库的 guard_hits 表做滑动窗口，
多个 gunicorn 进程共享同一个库，计数口径一致。所有超限、滑块触发与结果写 guard_events 留痕（保留 30 天），
运维页 /ops/guard 可查（需运维口令，与队列页同一口令）。
"""
import hashlib
import json
import os
import secrets
from datetime import datetime, timedelta

from common.ferry_package import qr_token_digest


def _env_int(name, default):
    return int(os.environ.get(name, str(default)))


_BYTES_PER_MB = 1024 * 1024

# ---- 硬约束（第 1 条：限流与上传上限）----
# 单令牌每小时最多收下的记录条数。正常一台设备每班 1 条、加上本班修改与补充上报，一小时也就 1–3 条；
# 12 条留足余量（替班、反复改单），又能把一个令牌每小时能写进磁盘的量封顶。
TOKEN_RECORDS_PER_HOUR = _env_int("COLLECTOR_TOKEN_SUBMITS_PER_HOUR", 12)
# 单令牌每小时最多收下的照片张数（铭牌照 + 故障照）。正常一条 1 张铭牌照 + 少量故障照，30 张足够。
TOKEN_PHOTOS_PER_HOUR = _env_int("COLLECTOR_TOKEN_PHOTOS_PER_HOUR", 30)
# 单张照片上限（手机原图一般 3–10 MB，默认 15 MB）与单次提交总大小上限（铭牌照 + 若干故障照，默认 60 MB）
MAX_PHOTO_BYTES = int(float(os.environ.get("COLLECTOR_MAX_PHOTO_MB", "15")) * _BYTES_PER_MB)
MAX_FORM_BYTES = int(float(os.environ.get("COLLECTOR_MAX_FORM_MB", "60")) * _BYTES_PER_MB)
# 每小时限额的滑动窗口
HOURLY_WINDOW = timedelta(hours=1)

# ---- 分级滑块（第 1 条：只抬高成本）----
SLIDER_WINDOW = timedelta(minutes=_env_int("COLLECTOR_SLIDER_WINDOW_MINUTES", 10))
# 主维度：同 IP + 同令牌窗口内已收下这么多条，再提交须过滑块（正常 10 分钟 1–2 次，默认第 3 次起）
SLIDER_IP_TOKEN_RECORDS = _env_int("COLLECTOR_SLIDER_IP_TOKEN_SUBMITS", 2)
# 主维度：同 IP + 同令牌窗口内打开填表页这么多次（反复刷新、脚本刷开表记录），再打开须过滑块
SLIDER_IP_TOKEN_OPENS = _env_int("COLLECTOR_SLIDER_IP_TOKEN_OPENS", 30)
# 纯 IP 维度：窗口内同一 IP 打开/提交过的不同令牌数（300 人交班峰值的 2 倍）
SLIDER_IP_DISTINCT_TOKENS = _env_int("COLLECTOR_SLIDER_IP_DISTINCT_TOKENS", 600)
# 纯 IP 维度：窗口内同一 IP 扫到的不存在的令牌数（正常人几乎不会扫到；遍历猜令牌的脚本会大量命中）
SLIDER_IP_UNKNOWN_TOKENS = _env_int("COLLECTOR_SLIDER_IP_UNKNOWN_TOKENS", 30)
# 通过滑块后凭证的有效时长：期间本浏览器（同一 IP）不再出题；收下条数仍受每小时硬限额约束
SLIDER_PASS_DURATION = timedelta(minutes=_env_int("COLLECTOR_SLIDER_PASS_MINUTES", 10))

# 滑块题目的核对口径。位置用「占滑轨宽度的比例」（0–1），与手机屏幕宽度无关。
SLIDER_TARGET_RANGE = (0.3, 0.9)   # 缺口随机落在滑轨 30%–90% 处：太靠左一拖就到，太靠右手指够不着
SLIDER_TOLERANCE = 0.04            # 落点与缺口相差不超过滑轨宽度的 4%（手机上约 12 像素，手指能对准）
SLIDER_MIN_DRAG_MS = 300           # 拖动全程至少 0.3 秒：人手拖不了这么快，瞬移的是脚本
SLIDER_MIN_SAMPLES = 5             # 拖动轨迹至少 5 个采样点：只交一个终点坐标的是脚本
SLIDER_CHALLENGE_TTL = timedelta(minutes=2)   # 一道题 2 分钟内有效
SLIDER_MAX_ATTEMPTS = 3            # 一道题最多答 3 次，答错 3 次换题
# 同一 IP 在窗口内最多申请这么多道题：防脚本刷题把题目表刷大（正常人一次过，最多换几道）
SLIDER_CHALLENGES_PER_IP = 50
PASS_COOKIE = "slider_pass"        # 通过凭证 Cookie 名（库里只存摘要）

# 计数登记的种类
HIT_OPEN = "open"            # 打开填表页（含补充上报页）
HIT_ACCEPTED = "accepted"    # 收下一条记录（提交 / 补充上报 / 免检申报）
HIT_UNKNOWN = "unknown"      # 扫了不存在的令牌（404）

# 留痕事件种类（运维页与心跳统计按它分类）
EVENT_RECORD_LIMIT = "超出每小时提交上限"
EVENT_PHOTO_LIMIT = "超出每小时传图上限"
EVENT_OVERSIZE = "照片或提交超出大小上限"
EVENT_SLIDER_REQUIRED = "触发滑块验证"
EVENT_SLIDER_PASSED = "滑块验证通过"
EVENT_SLIDER_FAILED = "滑块验证未通过"
EVENT_CHALLENGE_FLOOD = "滑块题目申请过频"
EVENT_KINDS = (EVENT_RECORD_LIMIT, EVENT_PHOTO_LIMIT, EVENT_OVERSIZE, EVENT_SLIDER_REQUIRED, EVENT_SLIDER_PASSED,
               EVENT_SLIDER_FAILED, EVENT_CHALLENGE_FLOOD)
# 同一 IP 同一种事件在这段时间内只留一条痕（被脚本刷的时候留痕表不能跟着被刷大），次数累加在那一条上
EVENT_MERGE_WINDOW = timedelta(minutes=1)

# 计数登记只需覆盖最长的窗口（每小时限额）；留痕保留 30 天供事后查
HIT_RETENTION = timedelta(hours=2)
EVENT_RETENTION = timedelta(days=30)

GUARD_SCHEMA = """
CREATE TABLE IF NOT EXISTS guard_hits(      -- 工单 #9 第 1 条：限流与滑块分级的计数登记（滑动窗口，保留 2 小时）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL,                     -- 采集端服务器时间
    client_ip TEXT NOT NULL,
    token_hash TEXT NOT NULL,             -- 二维码令牌的 SHA-256（不存明文；不存在的令牌也只记摘要）
    kind TEXT NOT NULL,                   -- open 打开填表页 / accepted 收下一条记录 / unknown 不存在的令牌
    photos INTEGER NOT NULL DEFAULT 0     -- 收下的这条记录带的照片张数（每小时传图上限用）
);
CREATE INDEX IF NOT EXISTS idx_guard_hits_ip ON guard_hits(client_ip, at);
CREATE INDEX IF NOT EXISTS idx_guard_hits_token ON guard_hits(token_hash, at);
CREATE TABLE IF NOT EXISTS guard_events(    -- 超限、滑块触发与结果的留痕（保留 30 天，运维页 /ops/guard 可查）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL, last_at TEXT NOT NULL,  -- 首次与最近一次发生的时刻（1 分钟内同 IP 同种事件合并成一条）
    times INTEGER NOT NULL DEFAULT 1,     -- 合并的次数
    client_ip TEXT, token_hint TEXT,      -- 令牌只留前 6 位提示，与主系统令牌留痕口径一致
    device_code TEXT, kind TEXT NOT NULL, detail TEXT
);
CREATE INDEX IF NOT EXISTS idx_guard_events_at ON guard_events(at);
CREATE TABLE IF NOT EXISTS slider_challenges(  -- 滑块题目（2 分钟有效、最多答 3 次、答对即作废）
    challenge_id TEXT PRIMARY KEY, client_ip TEXT NOT NULL,
    target REAL NOT NULL,                 -- 缺口位置（占滑轨宽度的比例）
    issued_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, solved INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS slider_passes(   -- 滑块通过凭证（Cookie 明文只在手机上，库里只存摘要）
    pass_hash TEXT PRIMARY KEY, client_ip TEXT NOT NULL, expires_at TEXT NOT NULL
);
"""


class GuardRefusal(Exception):
    """超出硬限额：这次内容不收，带着给操作者看的提示文字（含几点以后可再交）。"""

    def __init__(self, message, event_kind, retry_after_seconds):
        super().__init__(message)
        self.message = message
        self.event_kind = event_kind
        self.retry_after_seconds = retry_after_seconds


def token_key(token):
    """令牌在计数表里的键：摘要，不存明文（与主系统令牌留痕、采集端作废清单同一摘要口径）。"""
    return qr_token_digest(token or "")


def token_hint(token):
    return (token or "")[:6]


def _since(now, window):
    return (now - window).isoformat()


# ---------------------------------------------------------------- 计数登记

def record_hit(connection, client_ip, token, kind, now, photos=0):
    """登记一次打开 / 收下 / 扫到不存在的令牌。不提交事务：与业务写入同一个事务提交（收下的记录与计数同生共死）。"""
    connection.execute("INSERT INTO guard_hits(at, client_ip, token_hash, kind, photos) VALUES (?,?,?,?,?)",
                       (now.isoformat(), client_ip, token_key(token), kind, photos))


def _count(connection, sql, args):
    return connection.execute(sql, args).fetchone()[0] or 0


# ---------------------------------------------------------------- 硬约束：每小时限额

def check_hourly_limits(connection, token, new_photos, now):
    """收下这条记录前核对本令牌近一小时的条数与照片数（第 1 条硬约束）。超限抛 GuardRefusal。

    提示里写明几点以后可再交：近一小时最早那次收下满一小时后，窗口里就腾出一个名额。
    """
    since = _since(now, HOURLY_WINDOW)
    rows = connection.execute(
        "SELECT at, photos FROM guard_hits WHERE token_hash=? AND kind=? AND at>=? ORDER BY at",
        (token_key(token), HIT_ACCEPTED, since)).fetchall()
    if not rows:
        return

    def free_at(index):
        moment = datetime.fromisoformat(rows[index]["at"]) + HOURLY_WINDOW
        return moment, max(int((moment - now).total_seconds()), 1)

    if len(rows) >= TOKEN_RECORDS_PER_HOUR:
        moment, seconds = free_at(len(rows) - TOKEN_RECORDS_PER_HOUR)
        raise GuardRefusal(
            f"这台设备一小时内已收到 {len(rows)} 次提交，达到每小时 {TOKEN_RECORDS_PER_HOUR} 次的上限，这次内容没有提交。"
            f"请 {moment:%H:%M} 以后再交；确有紧急情况请直接联系本事业部设备员。", EVENT_RECORD_LIMIT, seconds)
    used = sum(row["photos"] for row in rows)
    if new_photos and used + new_photos > TOKEN_PHOTOS_PER_HOUR:
        # 从最早的一条起累计腾出的张数，找到够放下这次照片的那一刻
        freed, index = 0, 0
        while index < len(rows) and used - freed + new_photos > TOKEN_PHOTOS_PER_HOUR:
            freed += rows[index]["photos"]
            index += 1
        moment, seconds = free_at(max(index - 1, 0))
        raise GuardRefusal(
            f"这台设备一小时内已收到 {used} 张照片，再加这次的 {new_photos} 张会超过每小时 {TOKEN_PHOTOS_PER_HOUR} 张的上限，"
            f"这次内容没有提交。可以减少故障照片后重试，或 {moment:%H:%M} 以后再交。", EVENT_PHOTO_LIMIT, seconds)


# ---------------------------------------------------------------- 分级滑块：何时触发

def slider_reason(connection, client_ip, token, now, for_submit):
    """这次访问是否要先过滑块。返回触发原因（写进留痕），不用过返回 None。

    for_submit：这次是提交（主维度看「已收下条数」）还是打开页面（主维度看「打开次数」）。
    先看纯 IP 维度（遍历行为，整个 IP 都要过），再看同 IP + 同令牌（只这一台）。
    """
    since = _since(now, SLIDER_WINDOW)
    minutes = int(SLIDER_WINDOW.total_seconds() // 60)
    distinct = _count(connection, "SELECT COUNT(DISTINCT token_hash) FROM guard_hits WHERE client_ip=? AND at>=? "
                                  "AND kind IN (?,?)", (client_ip, since, HIT_OPEN, HIT_ACCEPTED))
    if distinct >= SLIDER_IP_DISTINCT_TOKENS:
        return f"同一 IP {minutes} 分钟内访问了 {distinct} 台不同设备（阈值 {SLIDER_IP_DISTINCT_TOKENS}）"
    unknown = _count(connection, "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND at>=? AND kind=?",
                     (client_ip, since, HIT_UNKNOWN))
    if unknown >= SLIDER_IP_UNKNOWN_TOKENS:
        return f"同一 IP {minutes} 分钟内扫了 {unknown} 个不存在的二维码（阈值 {SLIDER_IP_UNKNOWN_TOKENS}）"
    if token is None:
        return None
    if for_submit:
        accepted = _count(connection, "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND token_hash=? AND at>=? "
                                      "AND kind=?", (client_ip, token_key(token), since, HIT_ACCEPTED))
        if accepted >= SLIDER_IP_TOKEN_RECORDS:
            return f"同一 IP 同一台设备 {minutes} 分钟内已提交 {accepted} 次（阈值 {SLIDER_IP_TOKEN_RECORDS}）"
    opens = _count(connection, "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND token_hash=? AND at>=? AND kind=?",
                   (client_ip, token_key(token), since, HIT_OPEN))
    if opens >= SLIDER_IP_TOKEN_OPENS:
        return f"同一 IP 同一台设备 {minutes} 分钟内打开了 {opens} 次填表页（阈值 {SLIDER_IP_TOKEN_OPENS}）"
    return None


def _pass_hash(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def has_valid_pass(connection, client_ip, cookie_value, now):
    """浏览器带来的通过凭证是否有效：库里有、没过期、且是同一个 IP 拿到的（凭证不能拿到别的出口去用）。"""
    if not cookie_value:
        return False
    row = connection.execute("SELECT * FROM slider_passes WHERE pass_hash=?", (_pass_hash(cookie_value),)).fetchone()
    return bool(row and row["client_ip"] == client_ip and datetime.fromisoformat(row["expires_at"]) > now)


# ---------------------------------------------------------------- 分级滑块：出题与核对

def issue_challenge(connection, client_ip, now):
    """出一道题：返回 {"challenge_id", "target"}；同一 IP 窗口内申请过多返回 None（调用方回 429 并留痕）。提交事务。"""
    issued = _count(connection, "SELECT COUNT(*) FROM slider_challenges WHERE client_ip=? AND issued_at>=?",
                    (client_ip, _since(now, SLIDER_WINDOW)))
    if issued >= SLIDER_CHALLENGES_PER_IP:
        return None
    low, high = SLIDER_TARGET_RANGE
    target = round(low + (high - low) * secrets.randbelow(10001) / 10000, 4)
    challenge_id = secrets.token_urlsafe(16)
    connection.execute("INSERT INTO slider_challenges(challenge_id, client_ip, target, issued_at) VALUES (?,?,?,?)",
                       (challenge_id, client_ip, target, now.isoformat()))
    connection.commit()
    return {"challenge_id": challenge_id, "target": target}


def _trail_looks_human(trail):
    """拖动轨迹的最低要求：采样点够多、全程不太快、手指确实一路往右挪过去（不是只交一个终点）。

    trail：[[毫秒, 位置比例], …]，由页面在拖动过程中逐点记下。这里只挡最省事的脚本，不做行为建模——
    滑块的定位就是抬高成本，不是硬防线（见模块说明）。
    """
    if not isinstance(trail, list) or len(trail) < SLIDER_MIN_SAMPLES:
        return False
    try:
        points = [(float(t), float(x)) for t, x in trail]
    except (TypeError, ValueError):
        return False
    if points[-1][0] - points[0][0] < SLIDER_MIN_DRAG_MS:
        return False
    # 中途要有若干个不同的位置（一路挪过去，而不是起点、终点两个值来回重复）
    return len({round(x, 3) for _, x in points}) >= SLIDER_MIN_SAMPLES - 1


def verify_challenge(connection, client_ip, challenge_id, position, trail, now):
    """核对一次作答。返回 (是否通过, 给操作者看的提示, 通过凭证明文或 None, 是否要换题)。提交事务。

    通过：题目存在、属于同一 IP、未过期、未答对过、作答次数未满，落点在缺口容差内，轨迹像人拖的。
    通过后题目作废（答对即用掉），发一个 SLIDER_PASS_DURATION 内有效的凭证（库里只存摘要）。
    """
    row = connection.execute("SELECT * FROM slider_challenges WHERE challenge_id=?", (challenge_id or "",)).fetchone()
    if (row is None or row["client_ip"] != client_ip or row["solved"]
            or datetime.fromisoformat(row["issued_at"]) + SLIDER_CHALLENGE_TTL < now):
        return False, "验证题已过期，已换一道新题，请重新拖动滑块", None, True
    if row["attempts"] >= SLIDER_MAX_ATTEMPTS:
        return False, "尝试次数太多，已换一道新题，请重新拖动", None, True
    connection.execute("UPDATE slider_challenges SET attempts=attempts+1 WHERE challenge_id=?", (challenge_id,))
    try:
        position = float(position)
    except (TypeError, ValueError):
        position = -1.0
    if abs(position - row["target"]) > SLIDER_TOLERANCE or not _trail_looks_human(trail):
        connection.commit()
        used_up = row["attempts"] + 1 >= SLIDER_MAX_ATTEMPTS
        return False, "没有对准缺口，" + ("已换一道新题，请重新拖动" if used_up else "请再拖一次"), None, used_up
    value = secrets.token_urlsafe(24)
    connection.execute("UPDATE slider_challenges SET solved=1 WHERE challenge_id=?", (challenge_id,))
    connection.execute("INSERT INTO slider_passes(pass_hash, client_ip, expires_at) VALUES (?,?,?)",
                       (_pass_hash(value), client_ip, (now + SLIDER_PASS_DURATION).isoformat()))
    connection.commit()
    return True, "验证通过", value, False


def parse_trail(text):
    """页面交来的轨迹是 JSON 文本；解析不了按「没有轨迹」处理（核对不通过）。"""
    try:
        trail = json.loads(text or "[]")
    except ValueError:
        return []
    return trail if isinstance(trail, list) else []


# ---------------------------------------------------------------- 留痕

def log_event(connection, client_ip, token, device_code, kind, detail, now):
    """写一条留痕。同一 IP 同一种事件 1 分钟内合并成一条（次数累加），被刷时留痕表不跟着膨胀。不提交事务。"""
    merged = connection.execute(
        "SELECT id FROM guard_events WHERE client_ip=? AND kind=? AND last_at>=? ORDER BY id DESC LIMIT 1",
        (client_ip, kind, _since(now, EVENT_MERGE_WINDOW))).fetchone()
    if merged:
        connection.execute("UPDATE guard_events SET times=times+1, last_at=?, detail=? WHERE id=?",
                           (now.isoformat(), detail, merged["id"]))
        return
    connection.execute(
        "INSERT INTO guard_events(at, last_at, client_ip, token_hint, device_code, kind, detail) VALUES (?,?,?,?,?,?,?)",
        (now.isoformat(), now.isoformat(), client_ip, token_hint(token), device_code or "", kind, detail))


def recent_events(connection, limit=200):
    return connection.execute("SELECT * FROM guard_events ORDER BY last_at DESC LIMIT ?", (limit,)).fetchall()


def event_counts(connection, now, window=timedelta(hours=24)):
    """近一段时间各类事件的次数（含合并的次数）：运维页与心跳包用。返回 {事件种类: 次数}，没发生的不列。"""
    return {row["kind"]: row["n"] for row in connection.execute(
        "SELECT kind, SUM(times) AS n FROM guard_events WHERE last_at>=? GROUP BY kind", (_since(now, window),))}


def current_thresholds():
    """运维页展示的现行阈值（都可用环境变量改，见 README「配置项」）。"""
    minutes = int(SLIDER_WINDOW.total_seconds() // 60)
    return [
        ("单令牌每小时最多收下", f"{TOKEN_RECORDS_PER_HOUR} 条记录"),
        ("单令牌每小时最多收下照片", f"{TOKEN_PHOTOS_PER_HOUR} 张"),
        ("单张照片上限 / 单次提交上限", f"{MAX_PHOTO_BYTES // _BYTES_PER_MB} MB / {MAX_FORM_BYTES // _BYTES_PER_MB} MB"),
        ("滑块：同 IP 同设备", f"{minutes} 分钟内已收下 {SLIDER_IP_TOKEN_RECORDS} 条再交，或打开 {SLIDER_IP_TOKEN_OPENS} 次"),
        ("滑块：同 IP 遍历", f"{minutes} 分钟内 {SLIDER_IP_DISTINCT_TOKENS} 台不同设备，或 {SLIDER_IP_UNKNOWN_TOKENS} 个不存在的码"),
        ("滑块通过后免验", f"{int(SLIDER_PASS_DURATION.total_seconds() // 60)} 分钟"),
    ]


# ---------------------------------------------------------------- 例行清理（后台进程调用）

def purge(connection, now):
    """清掉超出窗口的计数登记、30 天前的留痕、过期的题目与凭证。返回清理行数。提交事务。"""
    removed = 0
    for sql, args in (("DELETE FROM guard_hits WHERE at<?", (_since(now, HIT_RETENTION),)),
                      ("DELETE FROM guard_events WHERE last_at<?", (_since(now, EVENT_RETENTION),)),
                      ("DELETE FROM slider_challenges WHERE issued_at<?", (_since(now, HIT_RETENTION),)),
                      ("DELETE FROM slider_passes WHERE expires_at<?", (now.isoformat(),))):
        removed += connection.execute(sql, args).rowcount
    connection.commit()
    return removed
