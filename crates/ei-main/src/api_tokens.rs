//! 对外只读 API 的令牌、作用域、限流、调用审计与短时效照片签名链接（主系统，内网；#19 二期，对 #5 第 3、6 条）。
//!
//! 在双端架构里的位置：只在内网主系统。以后信息技术部或其他系统要取日报/月报、明细与通知，走 /api/v1/ 只读接口（api.rs），
//! 凭本模块签发的 API 令牌鉴权；管理员在后台「API 令牌」页签发与吊销（web/pages_phase2.rs）。
//!
//! 令牌规则（项目方 2026-12-11 定；安全补强来自 安全评审 P2-15）：
//!   - 只读：令牌只能调 /api/v1/ 下的 GET 接口，拿它访问任何页面或写操作都无效（页面只认网关身份）；
//!   - 作用域：每个令牌绑定①事业部范围（若干事业部，或明确勾选「全厂」）②接口集（ENDPOINT_SETS），越界一律 403；
//!   - 有效期：签发时必须给（默认 API_TOKEN_DEFAULT_DAYS 天，最长 API_TOKEN_MAX_DAYS 天），过期即失效，不提供永不过期；
//!   - 吊销：单个一键吊销，另有「全部吊销」应急按钮；每次调用都重新查库，吊销立即生效；
//!   - 库里只存 SHA-256 摘要，明文只在签发当场显示一次，丢了只能吊销重发；令牌以 eia_ 开头，便于泄露排查；
//!   - 调用审计：每次调用（含被拒的）写 api_access_log；签发/吊销令牌本身写后台操作留痕 audit_log；
//!   - 照片：默认不返回照片；令牌带「照片链接」接口集时，明细里附短时效签名链接（默认 5 分钟），只给压缩副本、永不给原图。
//! 限流（独立于页面，页面请求不计入、不受影响）：每个令牌每分钟 API_RATE_LIMIT_PER_MINUTE 次、全部令牌合计每分钟
//! API_GLOBAL_RATE_LIMIT_PER_MINUTE 次；被 429 拒绝的调用不计入额度。Rust 版主系统只有一个网页进程，计数放在进程内存
//! （滑动 60 秒窗口，互斥锁保护，多个请求线程并发安全），不再每次调用数一遍审计表；进程重启计数清零，可以接受。
//! 时间口径：令牌签发/过期时刻按厂区时区存（带偏移）；审计表用 UTC 毫秒时刻，与本机时区无关。

use crate::MainConfig;
use crate::scope::Scope;
use chrono::Duration;
use ei_core::calendar::{factory_now, moment_text, parse_moment};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

/// 接口集：报表。
pub const SET_REPORTS: &str = "reports";
/// 接口集：明细。
pub const SET_RECORDS: &str = "records";
/// 接口集：清单。
pub const SET_LISTS: &str = "lists";
/// 接口集：基础数据。
pub const SET_MASTER: &str = "master";
/// 接口集：通知。
pub const SET_NOTIFICATIONS: &str = "notifications";
/// 接口集：照片链接（不是独立接口：有它时明细里附照片签名链接；签发页默认不勾）。
pub const SET_PHOTO_LINKS: &str = "photo_links";
/// 接口集与说明（#5 第 6 条「可限定接口集」）。
pub const ENDPOINT_SETS: [(&str, &str); 6] = [
    (SET_REPORTS, "报表：日报/周报/月报汇总、完成情况统计"),
    (SET_RECORDS, "明细：点检记录（逐项结果）"),
    (SET_LISTS, "清单：异常事件、标红待复核、免检与事后补报"),
    (SET_MASTER, "基础数据：设备、班组"),
    (SET_NOTIFICATIONS, "通知拉取与当前告警"),
    (SET_PHOTO_LINKS, "照片短时效签名链接（只给压缩副本，不给原图；默认不勾）"),
];
/// 令牌明文前缀：一眼认出是本系统的只读 API 令牌（便于泄露排查），后接 43 位随机字符（32 字节熵）。
pub const TOKEN_PREFIX: &str = "eia_";
/// 页面上显示的令牌识别片段：前缀 + 前 6 位，够人工核对，不足以还原令牌。
const TOKEN_HINT_CHARS: usize = TOKEN_PREFIX.len() + 6;
/// 令牌用途名的最大字数：用途名在令牌清单、调用审计与操作留痕里整行显示，100 字足够写清「哪个部门的哪个系统 + 联系人」，
/// 再长会把清单页撑乱；页面输入框用同一上限（maxlength），超出部分服务端截断，不报错。
pub const TOKEN_NAME_MAX_CHARS: usize = 100;
/// 照片签名链接密钥文件（数据目录下，首次用到时随机生成；随备份一起备份，见 backup::config_sources）。
pub const LINK_SECRET_FILE: &str = "api_link_secret";
/// 审计里记下的路径与参数上限（防超长请求把审计表撑大）。
const AUDIT_PATH_MAX_CHARS: usize = 200;
const AUDIT_QUERY_MAX_CHARS: usize = 500;
const AUDIT_NOTE_MAX_CHARS: usize = 200;

fn env_number(name: &str, default: i64) -> i64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).filter(|v: &i64| *v > 0).unwrap_or(default)
}

/// 令牌默认有效期（天）：90，环境变量 API_TOKEN_DEFAULT_DAYS 可调。
pub fn token_default_days() -> i64 {
    env_number("API_TOKEN_DEFAULT_DAYS", 90)
}

/// 令牌最长有效期（天）：365，环境变量 API_TOKEN_MAX_DAYS 可调。
pub fn token_max_days() -> i64 {
    env_number("API_TOKEN_MAX_DAYS", 365)
}

/// 照片签名链接有效秒数：300（5 分钟），够对方系统拿到链接后立即下载，过时作废，链接被转发也很快失效。
pub fn photo_link_seconds() -> i64 {
    env_number("API_PHOTO_LINK_SECONDS", 300)
}

/// 每个令牌每分钟调用上限：60。原型规模（几十台设备、几个对接系统）下够用且远低于页面承载能力。
pub fn rate_limit_per_minute() -> usize {
    env_number("API_RATE_LIMIT_PER_MINUTE", 60) as usize
}

/// 全部令牌合计每分钟调用上限：600。
pub fn global_rate_limit_per_minute() -> usize {
    env_number("API_GLOBAL_RATE_LIMIT_PER_MINUTE", 600) as usize
}

/// 令牌的 SHA-256 摘要（库里只存它）。
pub fn token_digest(plain: &str) -> String {
    hex::encode(Sha256::digest(plain.as_bytes()))
}

/// 一个 API 令牌（库里的一行，不含明文）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ApiToken {
    /// 编号
    pub id: i64,
    /// 用途
    pub name: String,
    /// 识别片段
    pub token_hint: String,
    /// 事业部范围（None = 全厂）
    pub divisions: Option<Vec<String>>,
    /// 接口集
    pub endpoint_sets: Vec<String>,
    /// 签发人
    pub created_by: String,
    /// 签发时刻
    pub created_at: String,
    /// 到期时刻
    pub expires_at: String,
    /// 吊销人
    pub revoked_by: Option<String>,
    /// 吊销时刻
    pub revoked_at: Option<String>,
    /// 吊销原因
    pub revoke_reason: Option<String>,
}

impl ApiToken {
    /// 当前状态文字：有效 / 已过期 / 已吊销。
    pub fn status(&self) -> &'static str {
        if self.revoked_at.is_some() {
            return "已吊销";
        }
        match parse_moment(&self.expires_at) {
            Some(expires) if expires > factory_now() => "有效",
            _ => "已过期",
        }
    }

    /// 事业部范围（与页面账号同一套过滤口径，scope.rs）。
    pub fn scope(&self) -> Scope {
        Scope { divisions: self.divisions.clone() }
    }

    /// 是否有某接口集。
    pub fn has_set(&self, set: &str) -> bool {
        self.endpoint_sets.iter().any(|s| s == set)
    }
}

const TOKEN_COLUMNS: &str = "id, name, token_hint, divisions_json, endpoint_sets_json, created_by, created_at, expires_at, revoked_by, revoked_at, revoke_reason";

/// 签发前的校验与生成（校验口径只此一处）。
struct IssuePlan {
    name: String,
    divisions: Option<Vec<String>>,
    sets: Vec<String>,
    plain: String,
    expires_at: String,
}

impl IssuePlan {
    fn new(name: &str, divisions: Option<Vec<String>>, endpoint_sets: &[String], valid_days: i64) -> anyhow::Result<Self> {
        let name: String = name.trim().chars().take(TOKEN_NAME_MAX_CHARS).collect();
        anyhow::ensure!(!name.is_empty(), "请写明令牌用途（对接哪个系统）");
        let divisions = match divisions {
            None => None,
            Some(list) => {
                let mut list: Vec<String> = list.into_iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
                list.sort();
                list.dedup();
                anyhow::ensure!(!list.is_empty(), "请至少选择一个事业部，或明确勾选「全厂」");
                Some(list)
            }
        };
        let mut sets: Vec<String> = endpoint_sets.iter().filter(|s| ENDPOINT_SETS.iter().any(|(k, _)| k == s)).cloned().collect();
        sets.sort();
        sets.dedup();
        anyhow::ensure!(!sets.is_empty(), "请至少选择一个接口集");
        anyhow::ensure!((1..=token_max_days()).contains(&valid_days), "有效期须在 1 至 {} 天之间", token_max_days());
        use base64::Engine;
        let mut random = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut random);
        let plain = format!("{TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random));
        let expires_at = moment_text(&(factory_now() + Duration::days(valid_days)));
        Ok(Self { name, divisions, sets, plain, expires_at })
    }

    fn hint(&self) -> String {
        self.plain.chars().take(TOKEN_HINT_CHARS).collect()
    }

    fn divisions_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.divisions)
    }

    fn sets_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.sets)
    }

    fn audit_detail(&self, id: i64, valid_days: i64) -> String {
        format!(
            "#{id}「{}」；事业部：{}；接口集：{}；有效期 {valid_days} 天（至 {}）",
            self.name,
            Scope { divisions: self.divisions.clone() }.text(),
            self.sets.join("、"),
            self.expires_at.chars().take(16).collect::<String>().replace('T', " ")
        )
    }
}

/// 令牌不可用：（错误代码, 中文说明）。
pub type TokenRejected = (&'static str, &'static str);

/// 一次调用的审计内容。
pub struct CallRecord<'a> {
    /// 令牌（没带/无效时为空）
    pub token: Option<&'a ApiToken>,
    /// 来源地址
    pub remote_addr: &'a str,
    /// 方法
    pub method: &'a str,
    /// 路径
    pub path: &'a str,
    /// 查询串
    pub query: &'a str,
    /// HTTP 状态
    pub status: u16,
    /// 返回条数
    pub result_count: Option<i64>,
    /// 耗时（毫秒）
    pub duration_ms: i64,
    /// 拒绝原因代码
    pub note: &'a str,
}

/// 进程内的滑动窗口限流器（每个令牌 + 全部令牌合计，窗口 60 秒）。
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<(HashMap<i64, VecDeque<Instant>>, VecDeque<Instant>)>,
}

/// 限流窗口：60 秒。
const RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

impl RateLimiter {
    /// 受理一次调用：没超限就计数并返回本令牌剩余额度；超限返回拒绝代码（不计入额度）。
    pub fn admit(&self, token_id: i64) -> Result<usize, &'static str> {
        let now = Instant::now();
        let mut guard = self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (per_token, global) = &mut *guard;
        let trim = |queue: &mut VecDeque<Instant>| {
            while queue.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
                queue.pop_front();
            }
        };
        trim(global);
        let queue = per_token.entry(token_id).or_default();
        trim(queue);
        if queue.len() >= rate_limit_per_minute() {
            return Err("rate_limited");
        }
        if global.len() >= global_rate_limit_per_minute() {
            return Err("rate_limited_global");
        }
        queue.push_back(now);
        global.push_back(now);
        Ok(rate_limit_per_minute() - queue.len())
    }
}

/// 照片签名链接密钥：数据目录下的随机密钥文件，没有就生成（32 字节随机数的十六进制，Unix 权限 0600，#31 第 6 条）。
pub fn link_secret(config: &MainConfig) -> anyhow::Result<Vec<u8>> {
    let path = config.data_dir.join(LINK_SECRET_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if text.trim().len() >= 32 {
            let _ = ei_core::security::tighten_secret_file(&path);
            return Ok(text.trim().as_bytes().to_vec());
        }
    }
    let secret = crate::store::random_hex(32);
    ei_core::security::write_secret_file(&path, secret.as_bytes())?;
    Ok(secret.into_bytes())
}

/// HMAC-SHA256（RFC 2104），十六进制输出。
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut block_key = if key.len() > BLOCK { Sha256::digest(key).to_vec() } else { key.to_vec() };
    block_key.resize(BLOCK, 0);
    let inner_pad: Vec<u8> = block_key.iter().map(|b| b ^ 0x36).collect();
    let outer_pad: Vec<u8> = block_key.iter().map(|b| b ^ 0x5c).collect();
    let inner = Sha256::new().chain_update(&inner_pad).chain_update(message).finalize();
    hex::encode(Sha256::new().chain_update(&outer_pad).chain_update(inner).finalize())
}

/// 签名 = HMAC-SHA256(链接密钥, 「令牌编号|照片名|到期时刻」)：照片名、到期时刻、令牌任何一项被改都对不上。
pub fn sign_photo_link(secret: &[u8], token_id: i64, photo_name: &str, expires_unix: i64) -> String {
    hmac_sha256_hex(secret, format!("{token_id}|{photo_name}|{expires_unix}").as_bytes())
}

/// 签名对得上且没过期返回 true（常量时间比较）。
pub fn check_photo_signature(secret: &[u8], token_id: i64, photo_name: &str, expires_unix: i64, signature: &str) -> bool {
    if expires_unix < chrono::Utc::now().timestamp() {
        return false;
    }
    crate::identity::constant_time_eq(sign_photo_link(secret, token_id, photo_name, expires_unix).as_bytes(), signature.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_与_rfc4231_测试向量一致() {
        // RFC 4231 测试用例 2
        assert_eq!(hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn 限流_超额拒绝且被拒的不计入() {
        let limiter = RateLimiter::default();
        for _ in 0..rate_limit_per_minute() {
            assert!(limiter.admit(1).is_ok());
        }
        assert_eq!(limiter.admit(1), Err("rate_limited"));
        assert_eq!(limiter.admit(1), Err("rate_limited"));
        assert!(limiter.admit(2).is_ok(), "别的令牌不受影响");
    }

    #[test]
    fn 签名链接_改任何一项都对不上() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let expires = chrono::Utc::now().timestamp() + 60;
        let signature = sign_photo_link(secret, 7, "a.jpg", expires);
        assert!(check_photo_signature(secret, 7, "a.jpg", expires, &signature));
        assert!(!check_photo_signature(secret, 8, "a.jpg", expires, &signature));
        assert!(!check_photo_signature(secret, 7, "b.jpg", expires, &signature));
        assert!(!check_photo_signature(secret, 7, "a.jpg", expires + 1, &signature));
        let past = chrono::Utc::now().timestamp() - 1;
        assert!(!check_photo_signature(secret, 7, "a.jpg", past, &sign_photo_link(secret, 7, "a.jpg", past)), "过期即失效");
    }
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
