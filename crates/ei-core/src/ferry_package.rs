//! 摆渡包格式：采集端与主系统之间唯一的数据交换形式（业务规格「推进方式」：投递加密包文件 → 对侧导入）。
//!
//! 在双端架构里的位置：
//!   - 外 → 内（batch / heartbeat）：采集端生成，模拟摆渡搬到主系统收件箱，主系统校验后导入。
//!     一个 batch 包装多条记录（点检提交、免检申报、异常补充上报），每条记录带全局唯一的 submission_uuid，
//!     主系统按它逐条强幂等去重（#8 第 3 条：同包重投、打包重跑都不会重复入账）。
//!     heartbeat 是采集端定时投递的心跳包，主系统据此判断摆渡链路是否中断（#8 第 4 条）。
//!   - 内 → 外（config）：主系统生成配置包（白名单字段，见 ei-main 的 config_publish），搬到采集端配置收件箱。
//!   两个方向用同一种包格式、同一套校验；正式部署时把模拟摆渡换成厂里真实通道，本格式不变。
//!   Rust 重写不兼容 Python 版旧包（魔数换成 EIPKG/2，#18 口径：演示数据可弃）。
//!
//! 包文件结构（三段）：
//!   第 1 行：魔数 `EIPKG/2`；
//!   第 2 行：包头 JSON（明文）：pkg_id、kind、created_at、body_length、body_sha256；
//!   其余：包体 = 12 字节随机数 + AES-256-GCM 密文，明文为 {"pkg_id", "kind", "payload"}。
//!
//! 导入端按顺序做四道检查，任何一道不过就整包拒收（不部分导入）：
//!   ① 魔数与包头格式；② 包体长度与 SHA-256 校验和（检出截断、磁盘损坏等无意损坏）；
//!   ③ AES-GCM 认证解密（检出蓄意篡改与口令不符——校验和可被篡改者重算，认证标签不能）；
//!   ④ 密文内的 pkg_id/kind 与包头、文件名一致（防止把别的包体换进来或改名重放）。
//!
//! 加密强度说明：口令派生密钥 + 对称加密是【演示级】，只为原型模拟摆渡；正式版要换成非对称混合加密 + 签名
//! （外网只存内网公钥、私钥永不出内网），随正式部署工单落地，本模块不做、也不声称能过保密认定。

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 魔数（格式第 2 版：Rust 重写起）。
pub const PACKAGE_MAGIC: &[u8] = b"EIPKG/2";
/// 已写完整的包文件后缀。
pub const PACKAGE_SUFFIX: &str = ".pkg";
/// 写入过程中的临时后缀：摆渡程序和导入端只认 .pkg，看不到写了一半的文件。
pub const PARTIAL_SUFFIX: &str = ".part";

/// 单包上限：一次提交带铭牌照 + 若干故障照，手机原图单张通常 3–10 MB；上限留足 120 MB，
/// 超过的包视为异常直接拒收，防止撑爆导入端内存。
pub const MAX_PACKAGE_BYTES: usize = 120 * 1024 * 1024;

/// 口令派生密钥时的固定前缀，避免同一口令在别处复用时得到同一把密钥。
const KEY_DERIVATION_CONTEXT: &[u8] = b"equip-inspection/ferry-package/v2:";
/// AES-GCM 随机数长度（96 位，算法标准长度）。
const NONCE_BYTES: usize = 12;

/// 包种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 外→内：一批记录（#8 第 5 条切分封包）
    Batch,
    /// 外→内：采集端心跳（#8 第 4 条）
    Heartbeat,
    /// 内→外：采集端配置（白名单字段）
    Config,
}

impl Kind {
    /// 包头与文件名里的种类名。
    pub fn key(self) -> &'static str {
        match self {
            Kind::Batch => "batch",
            Kind::Heartbeat => "heartbeat",
            Kind::Config => "config",
        }
    }

    /// 由种类名还原。
    pub fn from_key(key: &str) -> Option<Kind> {
        match key {
            "batch" => Some(Kind::Batch),
            "heartbeat" => Some(Kind::Heartbeat),
            "config" => Some(Kind::Config),
            _ => None,
        }
    }
}

/// 外→内方向允许的包种类（主系统收件只认这些）。
pub const INBOUND_KINDS: [Kind; 2] = [Kind::Batch, Kind::Heartbeat];
/// 内→外方向允许的包种类（采集端配置收件只认这个）。
pub const OUTBOUND_KINDS: [Kind; 1] = [Kind::Config];

/// batch 包里的记录种类。
pub const RECORD_SUBMISSION: &str = "submission";
/// 免检申报（业务规格 第 8 条②）。
pub const RECORD_EXCEPTION: &str = "exception";
/// 追加异常补充上报（#9 第 2 条，非原终端）。
pub const RECORD_SUPPLEMENT: &str = "supplement";

/// 包未通过校验；内容是给设备员/管理员看的中文原因。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PackageRejected(pub String);

/// 包头（明文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    /// 包编号（128 位随机数的十六进制）
    pub pkg_id: String,
    /// 包种类名
    pub kind: String,
    /// 生成时刻（UTC，RFC 3339）
    pub created_at: String,
    /// 包体字节数
    pub body_length: usize,
    /// 包体 SHA-256（十六进制）
    pub body_sha256: String,
}

#[derive(Serialize, Deserialize)]
struct Inner {
    pkg_id: String,
    kind: String,
    payload: Value,
}

/// 设备二维码令牌的摘要（SHA-256 十六进制）。配置包里的「已作废令牌」清单只给摘要，
/// 主系统令牌留痕表也只存摘要——两端必须用同一个算法，所以放在双端共用的包格式模块里（#6）。
pub fn qr_token_digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// 读取两端共享的摆渡口令（环境变量 FERRY_PASSPHRASE）。不设默认值：写死在代码里等于任何人都能伪造包。
pub fn passphrase_from_env() -> anyhow::Result<String> {
    let value = std::env::var("FERRY_PASSPHRASE").unwrap_or_default();
    if value.is_empty() {
        anyhow::bail!("未设置环境变量 FERRY_PASSPHRASE（采集端与主系统共享的摆渡口令）");
    }
    Ok(value)
}

fn cipher(passphrase: &str) -> Aes256Gcm {
    let mut hasher = Sha256::new();
    hasher.update(KEY_DERIVATION_CONTEXT);
    hasher.update(passphrase.as_bytes());
    let key = hasher.finalize();
    Aes256Gcm::new_from_slice(&key).expect("SHA-256 摘要正好 32 字节")
}

/// 新的随机编号（128 位随机数的十六进制），包编号与记录编号（submission_uuid）都用它。
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 文件名以 UTC 创建时间开头，按文件名排序即按生成先后排序（避免乱序导入把新版本顶掉）。
pub fn package_filename(created_at: &DateTime<Utc>, kind: Kind, pkg_id: &str) -> String {
    format!("{}_{}_{}{}", created_at.format("%Y%m%dT%H%M%S%6fZ"), kind.key(), pkg_id, PACKAGE_SUFFIX)
}

#[derive(Serialize)]
struct InnerRef<'a> {
    pkg_id: &'a str,
    kind: &'a str,
    payload: &'a Value,
}

/// 把 payload 封成摆渡包，返回（pkg_id, 文件名, 包字节）。
/// #28③：用借用结构序列化，避免把几十 MB 的照片 base64 payload 整棵 JSON 树 clone 一份。
pub fn build_package(kind: Kind, payload: &Value, passphrase: &str, created_at: DateTime<Utc>) -> (String, String, Vec<u8>) {
    let pkg_id = new_id();
    let inner = InnerRef { pkg_id: &pkg_id, kind: kind.key(), payload };
    let plaintext = serde_json::to_vec(&inner).expect("JSON 序列化不会失败");
    let mut nonce = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ciphertext = cipher(passphrase)
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
        .expect("AES-GCM 加密不会失败");
    let mut body = nonce.to_vec();
    body.extend_from_slice(&ciphertext);
    let header = Header {
        pkg_id: pkg_id.clone(),
        kind: kind.key().to_string(),
        created_at: created_at.to_rfc3339(),
        body_length: body.len(),
        body_sha256: hex::encode(Sha256::digest(&body)),
    };
    let mut data = PACKAGE_MAGIC.to_vec();
    data.push(b'\n');
    data.extend_from_slice(&serde_json::to_vec(&header).expect("JSON 序列化不会失败"));
    data.push(b'\n');
    data.extend_from_slice(&body);
    let filename = package_filename(&created_at, kind, &pkg_id);
    (pkg_id, filename, data)
}

/// 把目录项落盘（fsync 目录）：Linux/Unix 下文件写完或改名后，只有对所在目录也做 fsync，
/// 才能保证宿主机突然断电后新目录项/改名结果不丢失（#26 问题①，#2 收妥持久性口径）。
/// Windows 上目录不支持以普通文件方式 fsync，由文件系统元日志保障，直接返回 Ok。
pub fn sync_dir(directory: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(directory)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
    }
    Ok(())
}

/// 先写 .part 临时文件、落盘后再改名为 .pkg 并对目录 fsync：改名是原子操作，摆渡程序不会搬走写了一半的包，
/// 宿主机断电后已改名的 .pkg 目录项也不会回退丢失（#26 问题①）。
pub fn write_atomically(directory: &Path, filename: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let final_path = directory.join(filename);
    let partial_path = directory.join(format!("{filename}{PARTIAL_SUFFIX}"));
    let written = (|| {
        let mut file = fs::File::create(&partial_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&partial_path, &final_path)
    })();
    if let Err(error) = written {
        // 工单 #64：写不成就当场删掉半截文件。每次重试都换新文件名，磁盘满时不删会越堆越满
        let _ = fs::remove_file(&partial_path);
        return Err(error);
    }
    sync_dir(directory)?;
    Ok(final_path)
}

/// 断电、进程被杀留下的 .part 半截文件：闲置这么久以上才清（秒）。一个包写盘不会超过几分钟，一小时足够保守。
const PARTIAL_IDLE_SECONDS: u64 = 3600;

/// 清掉目录里早就没人写的 .part 半截文件（工单 #64），返回删掉的个数。目录不存在、读不了都算没有。
pub fn sweep_partials(directory: &Path) -> usize {
    let Ok(entries) = fs::read_dir(directory) else { return 0 };
    let now = std::time::SystemTime::now();
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(PARTIAL_SUFFIX))
        .filter(|entry| {
            let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
            modified.and_then(|at| now.duration_since(at).ok()).is_some_and(|idle| idle.as_secs() >= PARTIAL_IDLE_SECONDS)
        })
        .filter(|entry| fs::remove_file(entry.path()).is_ok())
        .count()
}

/// 从包文件名读出包的生成时刻（UTC；batch 包取包内最早收妥时刻，见采集端封包）与种类；不是本系统的文件名返回 None。
/// 只看文件名、不读文件：包读不出来的时候（权限、磁盘出错）也要能知道它最早装着什么时候的记录（工单 #64 防误判漏检）。
pub fn parse_filename(filename: &str) -> Option<(DateTime<Utc>, Kind)> {
    let mut parts = filename.strip_suffix(PACKAGE_SUFFIX)?.splitn(3, '_');
    let (stamp, kind, _pkg_id) = (parts.next()?, parts.next()?, parts.next()?);
    let moment = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%6fZ").ok()?;
    Some((moment.and_utc(), Kind::from_key(kind)?))
}

fn reject<T>(reason: impl Into<String>) -> Result<T, PackageRejected> {
    Err(PackageRejected(reason.into()))
}

/// 校验并解开一个摆渡包，返回（包头, payload）；任何一道检查不过返回 PackageRejected（原因给人看）。
pub fn open_package(filename: &str, data: &[u8], passphrase: &str, expected: &[Kind]) -> Result<(Header, Value), PackageRejected> {
    if data.len() > MAX_PACKAGE_BYTES {
        return reject(format!("包大小 {} 字节超过上限 {MAX_PACKAGE_BYTES}", data.len()));
    }
    // ① 魔数与包头
    let mut parts = data.splitn(3, |b| *b == b'\n');
    let (Some(magic), Some(header_bytes), Some(body)) = (parts.next(), parts.next(), parts.next()) else {
        return reject("不是本系统的摆渡包（魔数不符或结构残缺）");
    };
    if magic != PACKAGE_MAGIC {
        return reject("不是本系统的摆渡包（魔数不符或结构残缺）");
    }
    let header: Header = match serde_json::from_slice(header_bytes) {
        Ok(h) => h,
        Err(_) => return reject("包头无法解析或缺字段"),
    };
    let Some(kind) = Kind::from_key(&header.kind) else {
        return reject(format!("未知包种类 {}", header.kind));
    };
    if !expected.contains(&kind) {
        return reject(format!("包种类 {} 不该出现在这个方向的通道里", header.kind));
    }
    // ② 长度与校验和：检出截断、位翻转等无意损坏
    if body.len() != header.body_length {
        return reject(format!("包体长度 {} 与包头声明 {} 不符（传输截断或损坏）", body.len(), header.body_length));
    }
    if hex::encode(Sha256::digest(body)) != header.body_sha256 {
        return reject("包体 SHA-256 校验和不符（内容被改动或损坏）");
    }
    // ③ 认证解密：检出蓄意篡改（篡改者可以重算校验和，但算不出认证标签）与口令不一致
    if body.len() <= NONCE_BYTES {
        return reject("包体过短，缺少密文");
    }
    let (nonce, ciphertext) = body.split_at(NONCE_BYTES);
    let plaintext = match cipher(passphrase).decrypt(Nonce::from_slice(nonce), ciphertext) {
        Ok(p) => p,
        Err(_) => return reject("解密认证失败（包被篡改，或两端摆渡口令不一致）"),
    };
    let inner: Inner = match serde_json::from_slice(&plaintext) {
        Ok(i) => i,
        Err(_) => return reject("解密后内容不是合法 JSON"),
    };
    // ④ 内外一致：密文里的 pkg_id/kind 必须与包头、文件名一致
    if inner.pkg_id != header.pkg_id || inner.kind != header.kind {
        return reject("密文内的包编号/种类与包头不一致（包头被替换）");
    }
    if !filename.ends_with(&format!("_{}_{}{}", header.kind, header.pkg_id, PACKAGE_SUFFIX)) {
        return reject("文件名与包编号不一致（包被改名）");
    }
    if !inner.payload.is_object() {
        return reject("包内缺少数据主体");
    }
    Ok((header, inner.payload))
}

/// 列出目录里已写完整的 .pkg 文件名（按文件名即生成时间排序）。目录不存在返回空。
pub fn list_ready_packages(directory: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(directory) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.ends_with(PACKAGE_SUFFIX))
        .collect();
    names.sort();
    names
}

/// 把处理完的包从收件目录移到归档/隔离目录，成功返回 true。
/// 收件目录与数据目录常在不同的卷上（compose 里就是两个命名卷），跨卷改名会失败，此时改为复制后删除。
/// 失败只打日志、不中断：导入端靠记录编号去重，下一轮不会重复导入。
pub fn archive_package(path: &Path, directory: &Path, filename: &str) -> bool {
    let target = directory.join(filename);
    let result = fs::create_dir_all(directory).and_then(|_| match fs::rename(path, &target) {
        Ok(()) => Ok(()),
        Err(_) => fs::copy(path, &target).and_then(|_| fs::remove_file(path)),
    });
    if let Err(error) = result {
        tracing::warn!("[摆渡包] 归档 {filename} 失败：{error}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PASS: &str = "test-passphrase";

    #[test]
    fn 封包解包往返() {
        let (pkg_id, filename, data) = build_package(Kind::Batch, &json!({"records": []}), PASS, Utc::now());
        let (header, payload) = open_package(&filename, &data, PASS, &INBOUND_KINDS).expect("能解开");
        assert_eq!(header.pkg_id, pkg_id);
        assert_eq!(payload["records"], json!([]));
    }

    #[test]
    fn 四道检查逐一拒收() {
        let (_, filename, data) = build_package(Kind::Batch, &json!({"x": 1}), PASS, Utc::now());
        // ① 魔数
        assert!(open_package(&filename, b"HELLO\n{}\nabc", PASS, &INBOUND_KINDS).unwrap_err().0.contains("魔数"));
        // 方向不对
        assert!(open_package(&filename, &data, PASS, &OUTBOUND_KINDS).unwrap_err().0.contains("方向"));
        // ② 校验和：改包体最后一个字节
        let mut tampered = data.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(open_package(&filename, &tampered, PASS, &INBOUND_KINDS).unwrap_err().0.contains("校验和不符"));
        // ③ 口令不符
        assert!(open_package(&filename, &data, "other", &INBOUND_KINDS).unwrap_err().0.contains("解密认证失败"));
        // ④ 改名
        assert!(open_package("x_batch_other.pkg", &data, PASS, &INBOUND_KINDS).unwrap_err().0.contains("改名"));
        // 截断
        assert!(open_package(&filename, &data[..data.len() - 3], PASS, &INBOUND_KINDS).unwrap_err().0.contains("长度"));
    }

    #[test]
    fn 原子写入与列目录() {
        let dir = tempfile::tempdir().expect("临时目录");
        let (_, filename, data) = build_package(Kind::Heartbeat, &json!({}), PASS, Utc::now());
        write_atomically(dir.path(), &filename, &data).expect("写入");
        fs::write(dir.path().join("half.pkg.part"), b"x").expect("写入");
        assert_eq!(list_ready_packages(dir.path()), vec![filename]);
    }
}
