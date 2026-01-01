//! 采集端防滥用：分级滑块验证、按 IP 的计数登记与防滥用留痕（#9 第 1 条，行为以 Python 版 collector/abuse_guard.py 为标尺）。
//!
//! 在双端架构里的位置：
//!   手机 ─扫码→【采集端网页（web.rs）── 打开填表页 / 收下记录前先问本模块要不要过滑块】─摆渡包→ 主系统
//! 采集端在外网、操作者没有账号（业务规格 第 3 条），任何拿到（或猜）二维码链接的人都能访问。防线分两层：
//!   1. 硬约束：单令牌每小时条数 / 照片数硬限额与上传大小上限（web.rs 的 check_rate_limit、form.rs，令牌维度，原样保留）；
//!   2. 抬高成本：本模块的分级滑块（项目方 2026-12-11 定）——
//!      - 主维度「同 IP + 同令牌」：窗口内已收下 COLLECTOR_SLIDER_IP_TOKEN_SUBMITS 条（默认 2，即第 3 次起）再提交、
//!        或打开填表页达 COLLECTOR_SLIDER_IP_TOKEN_OPENS 次（默认 30），须先过滑块；
//!      - 纯 IP 维度只针对「短时间跨大量令牌遍历」：窗口内同一 IP 访问的不同令牌数达 COLLECTOR_SLIDER_IP_DISTINCT_TOKENS
//!        （默认 600 = 300 人共用一个出口交接班的 2 倍）、或扫到 COLLECTOR_SLIDER_IP_UNKNOWN_TOKENS 个（默认 30）不存在的码。
//!
//! 正常操作者碰不到滑块；滑块是自研的（不引第三方验证码服务），服务器出题、核对落点与拖动轨迹，通过后发短时凭证（Cookie）。
//! 滑块只抬高脚本批量滥用的成本，挡不住专门针对它写的脚本；真正的硬约束仍是第 1 层，两者叠加。
//! 所有超限、滑块触发与结果写 guard_events 留痕（保留 30 天），运维页 /ops/guard 可查（需运维口令，见 ops.rs）。
//! 表结构在 ops::SCHEMA（采集端本机库第 3 版）。

use axum::http::HeaderMap;
use chrono::Duration;
use ei_core::calendar::{FactoryTime, moment_text, parse_moment};
use rand::{Rng, RngCore};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

/// 计数登记的种类：打开填表页（含补充上报页）。
pub const HIT_OPEN: &str = "open";
/// 计数登记的种类：收下一条记录（点检提交 / 补充上报 / 免检申报）。
pub const HIT_ACCEPTED: &str = "accepted";
/// 计数登记的种类：扫了不存在的令牌（404；作废的旧标签回 410、有明确提示，不算在内）。
pub const HIT_UNKNOWN: &str = "unknown";
/// 计数登记的种类：运维口令验证失败（#31 第 5 条：防对 /ops/* 暴力猜口令）。
pub const HIT_OPS_AUTH_FAILED: &str = "ops_auth_failed";

/// 留痕事件种类（运维页按它分类，文案沿用 Python 版）。
pub const EVENT_RECORD_LIMIT: &str = "超出每小时提交上限";
/// 超出每小时传图上限。
pub const EVENT_PHOTO_LIMIT: &str = "超出每小时传图上限";
/// 照片或提交超出大小上限。
pub const EVENT_OVERSIZE: &str = "照片或提交超出大小上限";
/// 触发滑块验证。
pub const EVENT_SLIDER_REQUIRED: &str = "触发滑块验证";
/// 滑块验证通过。
pub const EVENT_SLIDER_PASSED: &str = "滑块验证通过";
/// 滑块验证未通过。
pub const EVENT_SLIDER_FAILED: &str = "滑块验证未通过";
/// 滑块题目申请过频。
pub const EVENT_CHALLENGE_FLOOD: &str = "滑块题目申请过频";
/// 运维口令验证失败（#31 第 5 条）。
pub const EVENT_OPS_AUTH_FAILED: &str = "运维口令验证失败";
/// 运维口令连续失败触发锁定（#31 第 5 条）。
pub const EVENT_OPS_AUTH_LOCKED: &str = "运维口令连续失败锁定";
/// 运维页按这个顺序列出各类事件次数。
pub const EVENT_KINDS: [&str; 9] = [
    EVENT_RECORD_LIMIT,
    EVENT_PHOTO_LIMIT,
    EVENT_OVERSIZE,
    EVENT_SLIDER_REQUIRED,
    EVENT_SLIDER_PASSED,
    EVENT_SLIDER_FAILED,
    EVENT_CHALLENGE_FLOOD,
    EVENT_OPS_AUTH_FAILED,
    EVENT_OPS_AUTH_LOCKED,
];

/// 通过凭证 Cookie 名（明文只在手机上，库里只存 SHA-256 摘要）。
pub const PASS_COOKIE: &str = "slider_pass";

/// 缺口随机落在滑轨 30%–90% 处：太靠左一拖就到，太靠右手指够不着（位置一律用「占滑轨宽度的比例」，与屏幕宽度无关）。
const TARGET_LOW: f64 = 0.3;
const TARGET_HIGH: f64 = 0.9;
/// 落点与缺口相差不超过滑轨宽度的 4%（手机上约 12 像素，手指能对准）。
const TOLERANCE: f64 = 0.04;
/// 拖动全程至少 0.3 秒：人手拖不了这么快，瞬移的是脚本。
const MIN_DRAG_MS: f64 = 300.0;
/// 拖动轨迹至少 5 个采样点：只交一个终点坐标的是脚本。
const MIN_SAMPLES: usize = 5;
/// 一道题 2 分钟内有效。
const CHALLENGE_TTL_MINUTES: i64 = 2;
/// 一道题最多答 3 次，答错 3 次换题。
const MAX_ATTEMPTS: i64 = 3;
/// 同一 IP 在窗口内最多申请这么多道题：防脚本刷题把题目表刷大（正常人一次过，最多换几道）。
const CHALLENGES_PER_IP: i64 = 50;
/// 同一 IP 同一种事件 1 分钟内只留一条痕，次数累加在那一条上（被刷时留痕表不跟着膨胀）。
const EVENT_MERGE_MINUTES: i64 = 1;
/// 计数登记只需覆盖最长的窗口（每小时限额），保留 2 小时；过期题目同口径清理。
const HIT_RETENTION_HOURS: i64 = 2;
/// 留痕保留 30 天供事后查。
const EVENT_RETENTION_DAYS: i64 = 30;
/// 运维页「近 24 小时」事件次数的统计范围。
const COUNT_WINDOW_HOURS: i64 = 24;
/// 运维页最近留痕明细的条数上限。
const RECENT_EVENTS_LIMIT: i64 = 200;
/// 令牌在留痕里只留前 6 位提示（与主系统令牌留痕口径一致）。
const TOKEN_HINT_CHARS: usize = 6;

/// 分级滑块的阈值与代理设置（环境变量，见 README 配置项）。
#[derive(Debug, Clone, Copy)]
pub struct GuardSettings {
    /// 计数窗口（COLLECTOR_SLIDER_WINDOW_MINUTES，默认 10 分钟）
    pub window_minutes: i64,
    /// 同 IP 同令牌窗口内已收下这么多条再提交须过滑块（COLLECTOR_SLIDER_IP_TOKEN_SUBMITS，默认 2：正常 10 分钟 1–2 次）
    pub ip_token_submits: i64,
    /// 同 IP 同令牌窗口内打开填表页这么多次须过滑块（COLLECTOR_SLIDER_IP_TOKEN_OPENS，默认 30）
    pub ip_token_opens: i64,
    /// 同 IP 窗口内访问的不同令牌数阈值（COLLECTOR_SLIDER_IP_DISTINCT_TOKENS，默认 600 = 300 人交班峰值的 2 倍）
    pub ip_distinct_tokens: i64,
    /// 同 IP 窗口内扫到的不存在令牌数阈值（COLLECTOR_SLIDER_IP_UNKNOWN_TOKENS，默认 30）
    pub ip_unknown_tokens: i64,
    /// 通过滑块后凭证有效分钟数（COLLECTOR_SLIDER_PASS_MINUTES，默认 10）
    pub pass_minutes: i64,
    /// 采集端前面有几层反向代理（COLLECTOR_TRUSTED_PROXY_HOPS，默认 0 = 直接对外，不信 X-Forwarded-For）
    pub trusted_proxy_hops: usize,
    /// 同一 IP 在窗口内运维口令验证失败这么多次即锁定（COLLECTOR_OPS_AUTH_MAX_FAILURES，默认 5；#31 第 5 条）
    pub ops_auth_max_failures: i64,
}

impl Default for GuardSettings {
    fn default() -> Self {
        GuardSettings {
            window_minutes: 10,
            ip_token_submits: 2,
            ip_token_opens: 30,
            ip_distinct_tokens: 600,
            ip_unknown_tokens: 30,
            pass_minutes: 10,
            trusted_proxy_hops: 0,
            ops_auth_max_failures: 5,
        }
    }
}

impl GuardSettings {
    /// 从环境变量读，没设或设错的取默认值。
    pub fn from_env() -> GuardSettings {
        let base = GuardSettings::default();
        let read = |name: &str, default: i64| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        GuardSettings {
            window_minutes: read("COLLECTOR_SLIDER_WINDOW_MINUTES", base.window_minutes).max(1),
            ip_token_submits: read("COLLECTOR_SLIDER_IP_TOKEN_SUBMITS", base.ip_token_submits),
            ip_token_opens: read("COLLECTOR_SLIDER_IP_TOKEN_OPENS", base.ip_token_opens),
            ip_distinct_tokens: read("COLLECTOR_SLIDER_IP_DISTINCT_TOKENS", base.ip_distinct_tokens),
            ip_unknown_tokens: read("COLLECTOR_SLIDER_IP_UNKNOWN_TOKENS", base.ip_unknown_tokens),
            pass_minutes: read("COLLECTOR_SLIDER_PASS_MINUTES", base.pass_minutes).max(1),
            trusted_proxy_hops: read("COLLECTOR_TRUSTED_PROXY_HOPS", 0).max(0) as usize,
            ops_auth_max_failures: read("COLLECTOR_OPS_AUTH_MAX_FAILURES", base.ops_auth_max_failures).max(1),
        }
    }

    fn window_since(&self, now: &FactoryTime) -> String {
        moment_text(&(*now - Duration::minutes(self.window_minutes)))
    }
}

/// 发请求的手机的出口 IP（按 IP 计数用）。前面有 N 层可信代理时取 X-Forwarded-For 从右数第 N 个（与 Python 版 ProxyFix 口径一致）；
/// 没有代理时只认 TCP 对端地址——千万不要无代理时信请求头，任何人都能伪造 IP 绕开计数。
pub fn client_ip(peer: Option<SocketAddr>, headers: &HeaderMap, trusted_proxy_hops: usize) -> String {
    if trusted_proxy_hops > 0 {
        let forwarded: Vec<String> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .collect();
        if forwarded.len() >= trusted_proxy_hops {
            return forwarded[forwarded.len() - trusted_proxy_hops].clone();
        }
    }
    peer.map(|addr| addr.ip().to_string()).unwrap_or_default()
}

/// 令牌在计数表里的键：摘要，不存明文（与作废清单同一摘要口径）。
pub fn token_key(token: &str) -> String {
    ei_core::ferry_package::qr_token_digest(token)
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn count(connection: &Connection, sql: &str, args: impl rusqlite::Params) -> rusqlite::Result<i64> {
    connection.query_row(sql, args, |row| row.get::<_, Option<i64>>(0)).map(|n| n.unwrap_or(0))
}

// ------------------------------------------------------------------ 计数登记

/// 登记一次打开 / 收下 / 扫到不存在的令牌。收下的计数与业务写入同一个事务（同生共死），调用方传事务即可。
pub fn record_hit(connection: &Connection, client_ip: &str, token: &str, kind: &str, now: &FactoryTime, photos: i64) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO guard_hits(at, client_ip, token_hash, kind, photos) VALUES (?,?,?,?,?)",
        params![moment_text(now), client_ip, token_key(token), kind, photos],
    )?;
    Ok(())
}

// ------------------------------------------------------------------ 分级滑块：何时触发

/// 这次访问是否要先过滑块。返回触发原因（写进留痕），不用过返回 None。
/// for_submit：这次是提交（主维度看「已收下条数」）还是打开页面（主维度看「打开次数」）。
/// 先看纯 IP 维度（遍历行为，整个 IP 都要过），再看同 IP + 同令牌（只这一台）。
pub fn slider_reason(connection: &Connection, settings: &GuardSettings, client_ip: &str, token: Option<&str>, now: &FactoryTime, for_submit: bool) -> rusqlite::Result<Option<String>> {
    let since = settings.window_since(now);
    let minutes = settings.window_minutes;
    let distinct = count(
        connection,
        "SELECT COUNT(DISTINCT token_hash) FROM guard_hits WHERE client_ip=? AND at>=? AND kind IN (?,?)",
        params![client_ip, since, HIT_OPEN, HIT_ACCEPTED],
    )?;
    if distinct >= settings.ip_distinct_tokens {
        return Ok(Some(format!("同一 IP {minutes} 分钟内访问了 {distinct} 台不同设备（阈值 {}）", settings.ip_distinct_tokens)));
    }
    let unknown = count(connection, "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND at>=? AND kind=?", params![client_ip, since, HIT_UNKNOWN])?;
    if unknown >= settings.ip_unknown_tokens {
        return Ok(Some(format!("同一 IP {minutes} 分钟内扫了 {unknown} 个不存在的二维码（阈值 {}）", settings.ip_unknown_tokens)));
    }
    let Some(token) = token else { return Ok(None) };
    let key = token_key(token);
    if for_submit {
        let accepted = count(
            connection,
            "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND token_hash=? AND at>=? AND kind=?",
            params![client_ip, key, since, HIT_ACCEPTED],
        )?;
        if accepted >= settings.ip_token_submits {
            return Ok(Some(format!("同一 IP 同一台设备 {minutes} 分钟内已提交 {accepted} 次（阈值 {}）", settings.ip_token_submits)));
        }
    }
    let opens = count(
        connection,
        "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND token_hash=? AND at>=? AND kind=?",
        params![client_ip, key, since, HIT_OPEN],
    )?;
    if opens >= settings.ip_token_opens {
        return Ok(Some(format!("同一 IP 同一台设备 {minutes} 分钟内打开了 {opens} 次填表页（阈值 {}）", settings.ip_token_opens)));
    }
    Ok(None)
}

/// 浏览器带来的通过凭证是否有效：库里有、没过期、且是同一个 IP 拿到的（凭证不能拿到别的出口去用）。
pub fn has_valid_pass(connection: &Connection, client_ip: &str, cookie_value: Option<&str>, now: &FactoryTime) -> rusqlite::Result<bool> {
    let Some(value) = cookie_value.filter(|v| !v.is_empty()) else { return Ok(false) };
    let row: Option<(String, String)> = connection
        .query_row("SELECT client_ip, expires_at FROM slider_passes WHERE pass_hash=?", [digest(value)], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    Ok(row.is_some_and(|(ip, expires)| ip == client_ip && parse_moment(&expires).is_some_and(|at| at > *now)))
}

// ------------------------------------------------------------------ 分级滑块：出题与核对

/// 一道滑块题。
pub struct Challenge {
    /// 题目编号
    pub challenge_id: String,
    /// 缺口位置（占滑轨宽度的比例）
    pub target: f64,
}

/// 出一道题（`BEGIN IMMEDIATE` 写事务，#34① 避免并发查计数+插入竞态）；同一 IP 窗口内申请过多返回 None（调用方回 429 并留痕）。
pub fn issue_challenge(connection: &mut Connection, settings: &GuardSettings, client_ip: &str, now: &FactoryTime) -> rusqlite::Result<Option<Challenge>> {
    ei_core::db::write_tx(connection, |tx| {
        let issued = count(tx, "SELECT COUNT(*) FROM slider_challenges WHERE client_ip=? AND issued_at>=?", params![client_ip, settings.window_since(now)])?;
        if issued >= CHALLENGES_PER_IP {
            return Ok(None);
        }
        // 缺口位置精确到万分之一（与 Python 版 randbelow(10001)/10000 同口径）
        let step = rand::thread_rng().gen_range(0..=10_000) as f64 / 10_000.0;
        let target = ((TARGET_LOW + (TARGET_HIGH - TARGET_LOW) * step) * 10_000.0).round() / 10_000.0;
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let challenge_id = hex::encode(bytes);
        tx.execute(
            "INSERT INTO slider_challenges(challenge_id, client_ip, target, issued_at) VALUES (?,?,?,?)",
            params![challenge_id, client_ip, target, moment_text(now)],
        )?;
        Ok(Some(Challenge { challenge_id, target }))
    })
}

/// 一次作答的核对结果。
pub struct Verdict {
    /// 是否通过
    pub passed: bool,
    /// 给操作者看的提示
    pub message: String,
    /// 通过凭证明文（只在通过时有，放进 Cookie）
    pub pass_value: Option<String>,
    /// 是否要换一道新题
    pub renew: bool,
}

impl Verdict {
    fn fail(message: &str, renew: bool) -> Verdict {
        Verdict { passed: false, message: message.into(), pass_value: None, renew }
    }
}

/// 拖动轨迹的最低要求：采样点够多、全程不太快、手指确实一路往右挪过去（不是只交一个终点）。
/// trail：[[毫秒, 位置比例], …]。这里只挡最省事的脚本，不做行为建模——滑块的定位就是抬高成本。
fn trail_looks_human(trail: &Value) -> bool {
    let Some(points) = trail.as_array() else { return false };
    if points.len() < MIN_SAMPLES {
        return false;
    }
    let parsed: Option<Vec<(f64, f64)>> = points
        .iter()
        .map(|p| {
            let pair = p.as_array()?;
            Some((pair.first()?.as_f64()?, pair.get(1)?.as_f64()?))
        })
        .collect();
    let Some(parsed) = parsed else { return false };
    let (Some(first), Some(last)) = (parsed.first(), parsed.last()) else { return false };
    if last.0 - first.0 < MIN_DRAG_MS {
        return false;
    }
    // 中途要有若干个不同的位置（一路挪过去，而不是起点、终点两个值来回重复）；按千分位去重
    let mut positions: Vec<i64> = parsed.iter().map(|(_, x)| (x * 1000.0).round() as i64).collect();
    positions.sort_unstable();
    positions.dedup();
    positions.len() >= MIN_SAMPLES - 1
}

/// 核对一次作答（`BEGIN IMMEDIATE` 写事务，#34① 避免并发重复答对同一道题并合并多条写盘）。
/// 通过：题目存在、属于同一 IP、未过期、未答对过、作答次数未满，落点在缺口容差内，轨迹像人拖的。
/// 通过后题目作废（答对即用掉），发一个有效期内的凭证（库里只存摘要）。
pub fn verify_challenge(connection: &mut Connection, settings: &GuardSettings, client_ip: &str, challenge_id: &str, position: &str, trail: &str, now: &FactoryTime) -> rusqlite::Result<Verdict> {
    let position_val: f64 = position.trim().parse().unwrap_or(-1.0);
    let trail_val: Value = serde_json::from_str(trail).unwrap_or(Value::Null);
    let human = trail_looks_human(&trail_val);
    ei_core::db::write_tx(connection, |tx| {
        let row: Option<(String, f64, String, i64, i64)> = tx
            .query_row(
                "SELECT client_ip, target, issued_at, attempts, solved FROM slider_challenges WHERE challenge_id=?",
                [challenge_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?;
        let Some((owner_ip, target, issued_at, attempts, solved)) = row else {
            return Ok(Verdict::fail("验证题已过期，已换一道新题，请重新拖动滑块", true));
        };
        let expired = parse_moment(&issued_at).is_none_or(|at| at + Duration::minutes(CHALLENGE_TTL_MINUTES) < *now);
        if owner_ip != client_ip || solved != 0 || expired {
            return Ok(Verdict::fail("验证题已过期，已换一道新题，请重新拖动滑块", true));
        }
        if attempts >= MAX_ATTEMPTS {
            return Ok(Verdict::fail("尝试次数太多，已换一道新题，请重新拖动", true));
        }
        tx.execute("UPDATE slider_challenges SET attempts=attempts+1 WHERE challenge_id=?", [challenge_id])?;
        if (position_val - target).abs() > TOLERANCE || !human {
            let used_up = attempts + 1 >= MAX_ATTEMPTS;
            let message = if used_up { "没有对准缺口，已换一道新题，请重新拖动" } else { "没有对准缺口，请再拖一次" };
            return Ok(Verdict::fail(message, used_up));
        }
        let mut bytes = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut bytes);
        let value = hex::encode(bytes);
        tx.execute("UPDATE slider_challenges SET solved=1 WHERE challenge_id=?", [challenge_id])?;
        tx.execute(
            "INSERT INTO slider_passes(pass_hash, client_ip, expires_at) VALUES (?,?,?)",
            params![digest(&value), client_ip, moment_text(&(*now + Duration::minutes(settings.pass_minutes)))],
        )?;
        Ok(Verdict { passed: true, message: "验证通过".into(), pass_value: Some(value), renew: false })
    })
}

// ------------------------------------------------------------------ 留痕

/// 在调用方已开启的 `BEGIN IMMEDIATE` 写事务里写一条留痕（1 分钟内同 IP 同种事件合并计次）。
pub(crate) fn log_event_in(connection: &Connection, client_ip: &str, token: Option<&str>, device_code: &str, kind: &str, detail: &str, now: &FactoryTime) -> rusqlite::Result<()> {
    let merge_since = moment_text(&(*now - Duration::minutes(EVENT_MERGE_MINUTES)));
    let merged: Option<i64> = connection
        .query_row(
            "SELECT id FROM guard_events WHERE client_ip=? AND kind=? AND last_at>=? ORDER BY id DESC LIMIT 1",
            params![client_ip, kind, merge_since],
            |row| row.get(0),
        )
        .optional()?;
    let at = moment_text(now);
    if let Some(id) = merged {
        connection.execute("UPDATE guard_events SET times=times+1, last_at=?, detail=? WHERE id=?", params![at, detail, id])?;
        return Ok(());
    }
    let hint: String = token.unwrap_or_default().chars().take(TOKEN_HINT_CHARS).collect();
    connection.execute(
        "INSERT INTO guard_events(at, last_at, client_ip, token_hint, device_code, kind, detail) VALUES (?,?,?,?,?,?,?)",
        params![at, at, client_ip, hint, device_code, kind, detail],
    )?;
    Ok(())
}

/// 写一条留痕（`BEGIN IMMEDIATE` 写事务，#34① 避免并发 1 分钟合并竞态）。同一 IP 同一种事件 1 分钟内合并成一条（次数累加），被刷时留痕表不跟着膨胀。
pub fn log_event(connection: &mut Connection, client_ip: &str, token: Option<&str>, device_code: &str, kind: &str, detail: &str, now: &FactoryTime) -> rusqlite::Result<()> {
    ei_core::db::write_tx(connection, |tx| log_event_in(tx, client_ip, token, device_code, kind, detail, now))
}

/// 最近的留痕明细（运维页用）。
pub fn recent_events(connection: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT at, last_at, times, client_ip, token_hint, device_code, kind, detail FROM guard_events ORDER BY last_at DESC LIMIT ?",
    )?;
    let rows = statement.query_map([RECENT_EVENTS_LIMIT], |row| {
        let at: String = row.get(0)?;
        let last_at: String = row.get(1)?;
        Ok(json!({
            "at_text": at.get(5..16).unwrap_or_default().replace('T', " "), "last_text": last_at.get(11..16).unwrap_or_default(),
            "times": row.get::<_, i64>(2)?, "client_ip": row.get::<_, String>(3)?, "token_hint": row.get::<_, String>(4)?,
            "device_code": row.get::<_, String>(5)?, "kind": row.get::<_, String>(6)?, "detail": row.get::<_, String>(7)?,
        }))
    })?;
    rows.collect()
}

/// 近 24 小时各类事件的次数（含合并的次数），按 EVENT_KINDS 顺序，没发生的记 0。
pub fn event_counts(connection: &Connection, now: &FactoryTime) -> rusqlite::Result<Vec<(String, i64)>> {
    let since = moment_text(&(*now - Duration::hours(COUNT_WINDOW_HOURS)));
    EVENT_KINDS
        .iter()
        .map(|kind| {
            let n = count(connection, "SELECT SUM(times) FROM guard_events WHERE kind=? AND last_at>=?", params![kind, since])?;
            Ok((kind.to_string(), n))
        })
        .collect()
}

/// 运维页展示的现行阈值（都可用环境变量改，见 README 配置项）。
pub fn current_thresholds(settings: &GuardSettings, records_per_hour: i64, photos_per_hour: i64, photo_mb: &str, form_mb: &str) -> Vec<(String, String)> {
    let minutes = settings.window_minutes;
    vec![
        ("单令牌每小时最多收下".into(), format!("{records_per_hour} 条记录")),
        ("单令牌每小时最多收下照片".into(), format!("{photos_per_hour} 张")),
        ("单张照片上限 / 单次提交上限".into(), format!("{photo_mb} MB / {form_mb} MB")),
        ("滑块：同 IP 同设备".into(), format!("{minutes} 分钟内已收下 {} 条再交，或打开 {} 次", settings.ip_token_submits, settings.ip_token_opens)),
        ("滑块：同 IP 遍历".into(), format!("{minutes} 分钟内 {} 台不同设备，或 {} 个不存在的码", settings.ip_distinct_tokens, settings.ip_unknown_tokens)),
        ("滑块通过后免验".into(), format!("{} 分钟", settings.pass_minutes)),
        ("运维口令失败锁定".into(), format!("{minutes} 分钟内连续失败 {} 次即锁定", settings.ops_auth_max_failures)),
    ]
}

/// 某 IP 当前是否因运维口令连续失败处于锁定状态（#31 第 5 条）。
pub fn ops_auth_locked(connection: &Connection, settings: &GuardSettings, client_ip: &str, now: &FactoryTime) -> rusqlite::Result<bool> {
    let since = settings.window_since(now);
    let failures = count(
        connection,
        "SELECT COUNT(*) FROM guard_hits WHERE client_ip=? AND at>=? AND kind=?",
        params![client_ip, since, HIT_OPS_AUTH_FAILED],
    )?;
    Ok(failures >= settings.ops_auth_max_failures)
}

/// 在调用方已开启的 `BEGIN IMMEDIATE` 写事务里记录一次运维口令失败。
pub(crate) fn record_ops_auth_failure_in(connection: &Connection, settings: &GuardSettings, client_ip: &str, detail: &str, now: &FactoryTime) -> rusqlite::Result<bool> {
    connection.execute(
        "INSERT INTO guard_hits(at, client_ip, token_hash, kind, photos) VALUES (?,?,?,?,0)",
        params![moment_text(now), client_ip, "", HIT_OPS_AUTH_FAILED],
    )?;
    log_event_in(connection, client_ip, None, "", EVENT_OPS_AUTH_FAILED, detail, now)?;
    let locked = ops_auth_locked(connection, settings, client_ip, now)?;
    if locked {
        log_event_in(
            connection,
            client_ip,
            None,
            "",
            EVENT_OPS_AUTH_LOCKED,
            &format!("{} 分钟内运维口令验证失败达到 {} 次，已暂停受理", settings.window_minutes, settings.ops_auth_max_failures),
            now,
        )?;
    }
    Ok(locked)
}

/// 记录一次运维口令验证失败（#31 第 5 条、#34① 单事务 `BEGIN IMMEDIATE`）：同时写计数与防滥用留痕；达到锁定阈值时另记锁定留痕并返回 true。
pub fn record_ops_auth_failure(connection: &mut Connection, settings: &GuardSettings, client_ip: &str, detail: &str, now: &FactoryTime) -> rusqlite::Result<bool> {
    ei_core::db::write_tx(connection, |tx| record_ops_auth_failure_in(tx, settings, client_ip, detail, now))
}

// ------------------------------------------------------------------ 例行清理（后台进程调用）

/// 清掉超出窗口的计数登记、30 天前的留痕、过期的题目与凭证（由 `ops::run_housekeeping` 在同一 `BEGIN IMMEDIATE` 事务中调用）。返回清理行数。
pub fn purge(connection: &Connection, now: &FactoryTime) -> rusqlite::Result<usize> {
    let hits_before = moment_text(&(*now - Duration::hours(HIT_RETENTION_HOURS)));
    let events_before = moment_text(&(*now - Duration::days(EVENT_RETENTION_DAYS)));
    let mut removed = connection.execute("DELETE FROM guard_hits WHERE at<?", [&hits_before])?;
    removed += connection.execute("DELETE FROM guard_events WHERE last_at<?", [&events_before])?;
    removed += connection.execute("DELETE FROM slider_challenges WHERE issued_at<?", [&hits_before])?;
    removed += connection.execute("DELETE FROM slider_passes WHERE expires_at<?", [moment_text(now)])?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trail_needs_enough_distinct_samples_over_time() {
        let human = json!([[0, 0.0], [100, 0.1], [200, 0.2], [300, 0.3], [400, 0.4]]);
        assert!(trail_looks_human(&human));
        let teleport = json!([[0, 0.0], [10, 0.5]]);
        assert!(!trail_looks_human(&teleport));
        let too_fast = json!([[0, 0.0], [10, 0.1], [20, 0.2], [30, 0.3], [40, 0.4]]);
        assert!(!trail_looks_human(&too_fast));
    }

    #[test]
    fn client_ip_only_trusts_forwarded_header_behind_configured_proxies() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9, 10.0.0.2".parse().expect("头"));
        let peer: SocketAddr = "10.0.0.1:5000".parse().expect("地址");
        assert_eq!(client_ip(Some(peer), &headers, 0), "10.0.0.1");
        assert_eq!(client_ip(Some(peer), &headers, 1), "10.0.0.2");
        assert_eq!(client_ip(Some(peer), &headers, 2), "203.0.113.9");
        assert_eq!(client_ip(Some(peer), &headers, 3), "10.0.0.1");
    }
}
