//! 摆渡包格式：采集端与主系统之间唯一的数据交换形式（业务规格「推进方式」：投递加密包文件 → 对侧导入）。
//!
//! 在双端架构里的位置：
//!   - 外 → 内（batch / heartbeat）：采集端生成，模拟摆渡搬到主系统收件箱，主系统校验后导入。
//!     一个 batch 包装多条记录（点检提交、免检申报、异常补充上报），每条记录带全局唯一的 submission_uuid，
//!     主系统按它逐条强幂等去重（#8 第 3 条：同包重投、打包重跑都不会重复入账）。
//!     heartbeat 是采集端定时投递的心跳包，主系统据此判断摆渡链路是否中断（#8 第 4 条）。
//!   - 内 → 外（config）：主系统生成配置包（白名单字段，见 ei-main 的 config_publish），搬到采集端配置收件箱。
//!   两个方向用同一种包格式、同一套校验；正式部署时把模拟摆渡换成厂里真实通道，本格式不变。
//!   魔数 `EIPKG/2`：格式第 2 版，也是唯一在用的格式。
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

use aes_gcm::aead::{AeadInPlace, KeyInit};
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
/// AES-GCM 认证标签长度（128 位，算法标准长度），紧跟在密文后面。
const TAG_BYTES: usize = 16;
/// SHA-256 摘要写成十六进制的字符数：包头里的 body_sha256 恒为这么长，封包时先按这个长度留出位置。
const SHA256_HEX_CHARS: usize = 64;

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

/// 封包时密文里的那一层（借用，不拷贝 payload）。字段顺序就是明文 JSON 里的键顺序，属于包格式，不能调。
#[derive(Serialize)]
struct InnerRef<'a, T: Serialize + ?Sized> {
    pkg_id: &'a str,
    kind: &'a str,
    payload: &'a T,
}

/// 只数字节数、不留内容的写入目标：封包第一遍用它量出明文长度（工单 #72②）。
struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 把 payload 封成摆渡包，返回（pkg_id, 文件名, 包字节）。包编号与加密随机数每次新取。
///
/// payload 可以是 JSON 值，也可以是能序列化成 JSON 对象的结构（采集端组 batch 包时直接传 `BatchPayload`，
/// 不必先把几十 MB 的记录整棵转成 JSON 值再拷一份）。传 JSON 值时对象的键按字典序写出，传结构时按字段声明顺序——
/// 导入端按 JSON 解析，两种写法等价；batch 的 payload 只有 `records` 一个键，两种写法连字节都相同（见对拍用例）。
pub fn build_package<T: Serialize + ?Sized>(kind: Kind, payload: &T, passphrase: &str, created_at: DateTime<Utc>) -> (String, String, Vec<u8>) {
    let pkg_id = new_id();
    let mut nonce = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut nonce);
    let data = seal(kind, payload, passphrase, created_at, &pkg_id, nonce);
    let filename = package_filename(&created_at, kind, &pkg_id);
    (pkg_id, filename, data)
}

/// 用给定的包编号与随机数封出包字节（[`build_package`] 的主体；随机的两样由调用方给，对拍用例才能逐字节比）。
///
/// 内存口径（工单 #72②）：满包接近 50 MB，采集端默认两个线程同时封（#65④），所以整个过程只申请**一块**包那么大的内存：
///   1. 先把明文序列化一遍、只数长度不留内容——包体长度随之确定，包头有多长也就确定了；
///   2. 按「魔数 + 包头 + 包体」的总长一次申请好，包头的位置先空着；
///   3. 明文直接序列化到包体的位置上，原地加密（密文与明文等长），认证标签接在后面；
///   4. 对包体算 SHA-256，最后把包头填回留好的位置。
///
/// #72② 之前明文、密文、包体、整包各有一份（峰值约为包大小的 4 倍，另加 payload 本身）。产出的字节与之前逐字节相同
/// （对拍用例 `t72_2_改动前后同样输入产出的包字节完全相同`），摆渡包格式第 2 版没有变化。
fn seal<T: Serialize + ?Sized>(kind: Kind, payload: &T, passphrase: &str, created_at: DateTime<Utc>, pkg_id: &str, nonce: [u8; NONCE_BYTES]) -> Vec<u8> {
    let inner = InnerRef { pkg_id, kind: kind.key(), payload };
    // 1. 量明文长度
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, &inner).expect("JSON 序列化不会失败");
    let plaintext_length = counter.0;
    let body_length = NONCE_BYTES + plaintext_length + TAG_BYTES;
    // 2. 包头除校验和以外都已确定；校验和是定长的十六进制串，先用等长的占位串算出包头长度
    let mut header = Header {
        pkg_id: pkg_id.to_string(),
        kind: kind.key().to_string(),
        created_at: created_at.to_rfc3339(),
        body_length,
        body_sha256: "0".repeat(SHA256_HEX_CHARS),
    };
    let header_length = serde_json::to_vec(&header).expect("JSON 序列化不会失败").len();
    let header_start = PACKAGE_MAGIC.len() + 1;
    let body_start = header_start + header_length + 1;
    let mut data = Vec::with_capacity(body_start + body_length);
    data.extend_from_slice(PACKAGE_MAGIC);
    data.push(b'\n');
    data.resize(header_start + header_length, b' ');
    data.push(b'\n');
    data.extend_from_slice(&nonce);
    // 3. 明文直接写到位、原地加密
    let plaintext_start = data.len();
    serde_json::to_writer(&mut data, &inner).expect("JSON 序列化不会失败");
    // 两遍序列化的长度必须一致（JSON 值与本系统的结构都是确定的）；真不一致说明 payload 的序列化有副作用，包头位置已经不对，不能出包
    assert_eq!(data.len() - plaintext_start, plaintext_length, "同一个 payload 两遍序列化的长度不一致");
    let tag = cipher(passphrase)
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"", &mut data[plaintext_start..])
        .expect("AES-GCM 加密不会失败");
    debug_assert_eq!(tag.len(), TAG_BYTES);
    data.extend_from_slice(&tag);
    // 4. 校验和算的是整个包体（随机数 + 密文 + 认证标签），算完填回包头
    header.body_sha256 = hex::encode(Sha256::digest(&data[body_start..]));
    let header_bytes = serde_json::to_vec(&header).expect("JSON 序列化不会失败");
    data[header_start..header_start + header_length].copy_from_slice(&header_bytes);
    data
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

fn check_size(bytes: u64) -> Result<(), PackageRejected> {
    if bytes > MAX_PACKAGE_BYTES as u64 {
        return reject(format!("包大小 {bytes} 字节超过上限 {MAX_PACKAGE_BYTES}"));
    }
    Ok(())
}

/// 读一个包文件：先看大小，超过上限的不读进内存、直接按拒收返回（工单 #99：原来整个读进来才判，几个 GB 的文件会把进程撑死，
/// 重启后又读到它）。外层 Err 是读不出来（没权限、磁盘出错、文件不在），由调用方按环境故障处理。
pub fn read_package(path: &Path) -> std::io::Result<Result<Vec<u8>, PackageRejected>> {
    if let Err(rejected) = check_size(fs::metadata(path)?.len()) {
        return Ok(Err(rejected));
    }
    fs::read(path).map(Ok)
}

/// 校验并解开一个摆渡包，返回（包头, payload）；任何一道检查不过返回 PackageRejected（原因给人看）。
///
/// 给手上只有借来的包字节的调用方用：解密要一块可写的内存，这里把包体拷一份再原地解密
/// （与 #72② 之前「解密另出一份明文」占的内存一样多）。自己读进来、解完就不要的包字节，
/// 用 [`open_package_owned`]，少一份整包大小的内存。两个函数的四道检查是同一份代码
/// （[`check_envelope`] 与 [`open_body`]），拒收原因逐字相同。
pub fn open_package(filename: &str, data: &[u8], passphrase: &str, expected: &[Kind]) -> Result<(Header, Value), PackageRejected> {
    let (header, body_start) = check_envelope(data, expected)?;
    let mut body = data[body_start..].to_vec();
    open_body(filename, header, &mut body, passphrase)
}

/// 同 [`open_package`]，但接管包字节、在原处解密，不另出一份明文（工单 #72②）。
///
/// 主系统导入一个接近 50 MB 的满包时，原来文件字节、解密出的明文、解析出的 JSON 三份同时在内存里（约为包大小的 3 倍），
/// 而且文件字节要等整个包导完才放；用本函数后解析期间只有「文件字节（原地变成明文）+ 解析出的 JSON」两份，
/// 返回时文件字节已经放掉。检查的顺序、每道的拒收原因与 [`open_package`] 完全相同（对拍用例守着）。
pub fn open_package_owned(filename: &str, mut data: Vec<u8>, passphrase: &str, expected: &[Kind]) -> Result<(Header, Value), PackageRejected> {
    let (header, body_start) = check_envelope(&data, expected)?;
    open_body(filename, header, &mut data[body_start..], passphrase)
}

/// 前两道检查（不需要口令，也不改动包字节）：包大小上限、① 魔数与包头格式及包种类、② 包体长度与 SHA-256 校验和。
/// 通过后返回（包头, 包体在 `data` 里的起始位置）。
fn check_envelope(data: &[u8], expected: &[Kind]) -> Result<(Header, usize), PackageRejected> {
    check_size(data.len() as u64)?;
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
    Ok((header, data.len() - body.len()))
}

/// 后两道检查：③ 在 `body`（随机数 + 密文 + 认证标签）上原地做 AES-GCM 认证解密，④ 核对密文内的包编号/种类与包头、文件名一致。
/// `body` 里的密文解密成功后变成明文，调用方不得再把它当包体用。
fn open_body(filename: &str, header: Header, body: &mut [u8], passphrase: &str) -> Result<(Header, Value), PackageRejected> {
    // ③ 认证解密：检出蓄意篡改（篡改者可以重算校验和，但算不出认证标签）与口令不一致
    if body.len() <= NONCE_BYTES {
        return reject("包体过短，缺少密文");
    }
    let (nonce, sealed) = body.split_at_mut(NONCE_BYTES);
    // 剩下的连一个认证标签都装不下：认证不可能通过，与标签对不上是同一个结论
    let Some(ciphertext_length) = sealed.len().checked_sub(TAG_BYTES) else {
        return reject("解密认证失败（包被篡改，或两端摆渡口令不一致）");
    };
    let (ciphertext, tag) = sealed.split_at_mut(ciphertext_length);
    if cipher(passphrase).decrypt_in_place_detached(Nonce::from_slice(nonce), b"", ciphertext, aes_gcm::Tag::from_slice(tag)).is_err() {
        return reject("解密认证失败（包被篡改，或两端摆渡口令不一致）");
    }
    let plaintext: &[u8] = ciphertext;
    let inner: Inner = match serde_json::from_slice(plaintext) {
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

/// 跨卷挪包：复制到暂存名、落盘、改成正式名、目录落盘，都做完才删原件（工单 #99）。
/// 先删后落盘的话，这时宿主机断电，收件箱里没了、归档里是空文件，整库恢复后要重放的包就丢了。
fn copy_then_remove(path: &Path, directory: &Path, target: &Path) -> std::io::Result<()> {
    let mut partial = target.as_os_str().to_owned();
    partial.push(PARTIAL_SUFFIX);
    let partial = std::path::PathBuf::from(partial);
    let copied = fs::copy(path, &partial).and_then(|_| fs::OpenOptions::new().write(true).open(&partial)?.sync_all()).and_then(|()| fs::rename(&partial, target));
    if let Err(error) = copied {
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    sync_dir(directory)?;
    fs::remove_file(path)
}

/// 把处理完的包从收件目录移到归档/隔离目录，成功返回 true。
/// 收件目录与数据目录常在不同的卷上（compose 里就是两个命名卷），跨卷改名会失败，此时改为复制后删除。
/// 失败只打日志、不中断：导入端靠记录编号去重，下一轮不会重复导入。
pub fn archive_package(path: &Path, directory: &Path, filename: &str) -> bool {
    let target = directory.join(filename);
    let result = fs::create_dir_all(directory).and_then(|_| match fs::rename(path, &target) {
        Ok(()) => Ok(()),
        Err(_) => copy_then_remove(path, directory, &target),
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
    use aes_gcm::aead::Aead;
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

    /// 工单 #72② 之前的封包写法，原样留在这里当对拍的标尺：明文、密文、包体、整包各拼一份。
    /// 与当时的 `build_package` 只差一处——随机取的包编号与随机数改成由参数给，两边才能逐字节比。
    fn seal_before_ticket_72(kind: Kind, payload: &Value, passphrase: &str, created_at: DateTime<Utc>, pkg_id: &str, nonce: [u8; NONCE_BYTES]) -> Vec<u8> {
        #[derive(Serialize)]
        struct OldInnerRef<'a> {
            pkg_id: &'a str,
            kind: &'a str,
            payload: &'a Value,
        }
        let inner = OldInnerRef { pkg_id, kind: kind.key(), payload };
        let plaintext = serde_json::to_vec(&inner).expect("JSON 序列化不会失败");
        let ciphertext = cipher(passphrase).encrypt(Nonce::from_slice(&nonce), plaintext.as_ref()).expect("AES-GCM 加密不会失败");
        let mut body = nonce.to_vec();
        body.extend_from_slice(&ciphertext);
        let header = Header {
            pkg_id: pkg_id.to_string(),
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
        data
    }

    /// 固定种子的伪随机字节（xorshift）：对拍要可重复，不用系统随机源；内容没有任何含义。
    fn pseudo_random_bytes(length: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(length + 8);
        while out.len() < length {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(length);
        out
    }

    /// 对拍用的包编号与随机数：由序号派生的固定值（真封包时这两样每次随机取，见 `封包每次新取包编号与随机数`）。
    fn fixed_identity(seed: u64) -> (String, [u8; NONCE_BYTES]) {
        let bytes = pseudo_random_bytes(16 + NONCE_BYTES, seed);
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&bytes[16..]);
        (hex::encode(&bytes[..16]), nonce)
    }

    /// 一条带照片的点检提交记录（虚构数据），按采集端组包的做法转成 JSON 值。
    fn sample_record(seed: u64, photo_bytes: usize) -> Value {
        use crate::contract::{PhotoBlob, Record, ResultEntry, SubmissionRecord};
        let record = Record::Submission {
            submission_uuid: format!("uuid-对拍-{seed:04}"),
            data: SubmissionRecord {
                device_code: format!("EQ-{seed:04}"),
                device_id: seed as i64,
                qr_token: format!("tok-{seed}"),
                biz_date: "2026-12-21".into(),
                shift_key: "early".into(),
                version: 1,
                signer: "张三".into(),
                received_at: "2026-12-21T09:30:00+08:00".into(),
                form_opened_at: "2026-12-21T09:28:10+08:00".into(),
                edit_reason: String::new(),
                discovered_at: String::new(),
                template_id: 7,
                template_version: 3,
                trial_run: false,
                plate_photo: Some(PhotoBlob::from_bytes(&pseudo_random_bytes(photo_bytes, seed * 2 + 1))),
                results: vec![ResultEntry {
                    item_id: 11,
                    item_name: "主轴温升 \"≤35℃\"\n（带引号、换行与反斜杠 \\ 的名称）".into(),
                    status: "abnormal".into(),
                    value: "36.5".into(),
                    note: "温升偏高\t已停机".into(),
                    auto_abnormal: true,
                    misfiled: false,
                    fault_photos: vec![PhotoBlob::from_bytes(&pseudo_random_bytes(photo_bytes / 3, seed * 2 + 2))],
                }],
            },
        };
        serde_json::to_value(&record).expect("序列化")
    }

    #[test]
    fn t72_2_改动前后同样输入产出的包字节完全相同() {
        let created = [
            DateTime::parse_from_rfc3339("2026-12-21T01:30:00Z").expect("时刻").with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-12-21T01:30:00.123456Z").expect("时刻").with_timezone(&Utc),
        ];
        // ① 各种 payload：空对象、心跳与配置那样的小对象、嵌套与各种 JSON 类型、需要转义的文字、带照片的 batch
        let mut payloads: Vec<(Kind, Value)> = vec![
            (Kind::Batch, json!({})),
            (Kind::Batch, json!({"records": []})),
            (Kind::Heartbeat, json!({"sent_at": "2026-12-21T09:30:00+08:00", "watermark": "2026-12-21T09:29:58+08:00", "unpacked_records": 3,
                "health": {"web_problem": null, "config_generated_at": "2026-12-21T08:00:00+08:00", "failed_tasks": 0, "disk_free_percent": 71}})),
            (Kind::Config, json!({"generated_at": "2026-12-21T08:00:00+08:00", "devices": [{"code": "EQ-0001", "name": "数控车床 \"甲\"", "items": [1, 2.5, -3, 1e-7, true, null]}],
                "revoked_token_digests": [], "nested": {"z": {"a": [[], {}, ""]}, "a": "\u{0001}控制字符与 emoji 🙂"}})),
            (Kind::Batch, json!({"records": [sample_record(1, 300_000), sample_record(2, 1), sample_record(3, 70_001)]})),
        ];
        // ② 明文长度逐字节变化：包体长度的位数会跨 99→100、999→1000，包头长度跟着变，留位置的算法每种都要对
        for length in (0..160).chain(900..1100) {
            payloads.push((Kind::Batch, json!({"records": [], "filler": "x".repeat(length)})));
        }
        let mut compared = 0;
        for (index, (kind, payload)) in payloads.iter().enumerate() {
            for (passphrase, created_at) in [(PASS, created[0]), ("另一个口令 other-passphrase", created[1])] {
                let (pkg_id, nonce) = fixed_identity(index as u64 + 1);
                let before = seal_before_ticket_72(*kind, payload, passphrase, created_at, &pkg_id, nonce);
                let after = seal(*kind, payload, passphrase, created_at, &pkg_id, nonce);
                assert!(before == after, "第 {index} 组 payload 改动前后包字节不同（前 {} 字节，后 {} 字节）", before.len(), after.len());
                assert_eq!(after.capacity(), after.len(), "包字节一次申请到位，没有多占也没有中途扩容");
                // 导入端照常解得开
                let filename = package_filename(&created_at, *kind, &pkg_id);
                let expected: &[Kind] = if *kind == Kind::Config { &OUTBOUND_KINDS } else { &INBOUND_KINDS };
                let (header, opened) = open_package(&filename, &after, passphrase, expected).expect("能解开");
                assert_eq!((header.pkg_id.as_str(), &opened), (pkg_id.as_str(), payload));
                compared += 1;
            }
        }
        assert!(compared > 700, "对拍了 {compared} 组");
    }

    #[test]
    fn t72_2_采集端直接传记录结构_与先转成json值再封_字节相同() {
        use crate::contract::BatchPayload;
        // 采集端组 batch 包：#72② 之前先 `serde_json::to_value(BatchPayload { records })` 再封，之后直接把结构交给封包
        let records = vec![sample_record(5, 200_000), sample_record(6, 50_000), sample_record(7, 0)];
        let created_at = DateTime::parse_from_rfc3339("2026-12-21T01:30:00Z").expect("时刻").with_timezone(&Utc);
        let (pkg_id, nonce) = fixed_identity(72);
        let as_value = serde_json::to_value(BatchPayload { records: records.clone() }).expect("序列化");
        let before = seal_before_ticket_72(Kind::Batch, &as_value, PASS, created_at, &pkg_id, nonce);
        let after = seal(Kind::Batch, &BatchPayload { records }, PASS, created_at, &pkg_id, nonce);
        assert!(before == after, "直接传结构与先转 JSON 值封出的包字节不同");
    }

    #[test]
    fn t72_2_摆渡包格式第2版的固定样本_字节不漂移() {
        // 固定输入封出的包，摘要由 #72② 之前的写法（上面原样留着的 seal_before_ticket_72）算出并写死在这里，
        // 另用独立的密码学库按格式说明独立解包、重拼核对过一次（字节相同）：以后谁改封包，格式第 2 版有一个字节变了都会在这里露出来
        let payload = json!({"records": [sample_record(9, 100_000)]});
        let created_at = DateTime::parse_from_rfc3339("2026-12-21T01:30:00Z").expect("时刻").with_timezone(&Utc);
        let (pkg_id, nonce) = fixed_identity(9);
        let data = seal(Kind::Batch, &payload, "golden-sample-passphrase", created_at, &pkg_id, nonce);
        assert_eq!(pkg_id, GOLDEN_PKG_ID);
        assert_eq!(data.len(), GOLDEN_PACKAGE_BYTES);
        assert_eq!(hex::encode(Sha256::digest(&data)), GOLDEN_PACKAGE_SHA256);
        assert_eq!(hex::encode(Sha256::digest(seal_before_ticket_72(Kind::Batch, &payload, "golden-sample-passphrase", created_at, &pkg_id, nonce))), GOLDEN_PACKAGE_SHA256);
    }

    /// 固定样本（见上一条用例）的包编号、包字节数与整包 SHA-256。
    const GOLDEN_PKG_ID: &str = "44efe501bc5102389a754156c9c09606";
    const GOLDEN_PACKAGE_BYTES: usize = 178_768;
    const GOLDEN_PACKAGE_SHA256: &str = "89abd9a38d044188d902774334152359ae813700ac7e6669c61e4017f54e6a52";

    #[test]
    fn 封包每次新取包编号与随机数() {
        // 对拍用例把包编号与随机数固定住了；真封包必须每次新取（同一把密钥下随机数重复会破坏 AES-GCM 的保密性）
        let created_at = Utc::now();
        let (first_id, _, first) = build_package(Kind::Batch, &json!({"records": []}), PASS, created_at);
        let (second_id, _, second) = build_package(Kind::Batch, &json!({"records": []}), PASS, created_at);
        assert_ne!(first_id, second_id);
        let nonce_of = |data: &[u8]| {
            let body = data.splitn(3, |byte| *byte == b'\n').nth(2).expect("包体").to_vec();
            body[..NONCE_BYTES].to_vec()
        };
        assert_ne!(nonce_of(&first), nonce_of(&second));
    }

    /// 工单 #72② 之前的拆包写法，原样留在这里当对拍的标尺（只改了名字）：解密另出一份明文，四道检查写在一个函数里。
    fn open_before_ticket_72(filename: &str, data: &[u8], passphrase: &str, expected: &[Kind]) -> Result<(Header, Value), PackageRejected> {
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

    /// 按格式拼一个包：包头如实写包体的长度与校验和（过得了前两道检查），包体由调用方给。用来造「包体本身有问题」的包。
    fn package_around(body: &[u8], pkg_id: &str, kind: &str) -> Vec<u8> {
        let header = Header {
            pkg_id: pkg_id.to_string(),
            kind: kind.to_string(),
            created_at: "2026-12-21T01:30:00+00:00".into(),
            body_length: body.len(),
            body_sha256: hex::encode(Sha256::digest(body)),
        };
        let mut data = PACKAGE_MAGIC.to_vec();
        data.push(b'\n');
        data.extend_from_slice(&serde_json::to_vec(&header).expect("序列化"));
        data.push(b'\n');
        data.extend_from_slice(body);
        data
    }

    /// 用正确的口令把任意明文加密成包体（随机数 + 密文 + 认证标签）。
    fn sealed_body(plaintext: &[u8], nonce: [u8; NONCE_BYTES]) -> Vec<u8> {
        let mut body = nonce.to_vec();
        body.extend_from_slice(&cipher(PASS).encrypt(Nonce::from_slice(&nonce), plaintext).expect("加密"));
        body
    }

    /// 包体从 `data` 的哪里开始（第二个换行之后）。
    fn body_start_of(data: &[u8]) -> usize {
        data.iter().enumerate().filter(|(_, byte)| **byte == b'\n').nth(1).expect("两个换行").0 + 1
    }

    /// 三种拆法各解一遍同一份输入：#72② 之前的写法、借字节的 open_package、接管字节的 open_package_owned。
    /// 三者必须给出相同的结果（解开的包头与 payload 相同，或拒收原因逐字相同）；返回这个共同的结果（拒收时是原因）。
    fn open_three_ways(filename: &str, data: &[u8], passphrase: &str, expected: &[Kind]) -> Result<(String, Value), String> {
        let simplify = |result: Result<(Header, Value), PackageRejected>| {
            result.map(|(header, payload)| (serde_json::to_string(&header).expect("序列化"), payload)).map_err(|rejected| rejected.0)
        };
        let before = simplify(open_before_ticket_72(filename, data, passphrase, expected));
        let borrowed = simplify(open_package(filename, data, passphrase, expected));
        let owned = simplify(open_package_owned(filename, data.to_vec(), passphrase, expected));
        assert_eq!(borrowed, before, "open_package 与 #72② 之前的结果不同");
        assert_eq!(owned, before, "open_package_owned 与 #72② 之前的结果不同");
        before
    }

    #[test]
    fn t72_2_两个拆包函数与改动前逐项对拍_结果与拒收原因逐字相同() {
        let created_at = DateTime::parse_from_rfc3339("2026-12-21T01:30:00Z").expect("时刻").with_timezone(&Utc);
        let (pkg_id, nonce) = fixed_identity(21);
        let payload = json!({"records": [sample_record(3, 2_000)]});
        let good = seal(Kind::Batch, &payload, PASS, created_at, &pkg_id, nonce);
        let filename = package_filename(&created_at, Kind::Batch, &pkg_id);
        let body_start = body_start_of(&good);
        let reason = |data: &[u8]| open_three_ways(&filename, data, PASS, &INBOUND_KINDS).expect_err("应拒收");

        // 正常包：三种拆法解出同样的包头与内容
        let (header, opened) = open_three_ways(&filename, &good, PASS, &INBOUND_KINDS).expect("能解开");
        assert!(header.contains(&pkg_id));
        assert_eq!(opened, payload);

        // ① 魔数错、结构残缺、包头坏、种类不认识、种类不该走这个方向
        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'X';
        assert_eq!(reason(&wrong_magic), "不是本系统的摆渡包（魔数不符或结构残缺）");
        assert_eq!(reason(b"EIPKG/2"), "不是本系统的摆渡包（魔数不符或结构残缺）");
        assert_eq!(reason(b"EIPKG/2\n{}"), "不是本系统的摆渡包（魔数不符或结构残缺）");
        assert_eq!(reason(b""), "不是本系统的摆渡包（魔数不符或结构残缺）");
        assert_eq!(reason(b"EIPKG/2\nnot-json\nabc"), "包头无法解析或缺字段");
        assert_eq!(reason(b"EIPKG/2\n{\"pkg_id\":\"x\"}\nabc"), "包头无法解析或缺字段");
        assert_eq!(reason(&package_around(&good[body_start..], &pkg_id, "mystery")), "未知包种类 mystery");
        assert_eq!(
            open_three_ways(&filename, &good, PASS, &OUTBOUND_KINDS).expect_err("方向不对"),
            "包种类 batch 不该出现在这个方向的通道里"
        );
        // ② 长度不符（截断、多出字节）、校验和不符（包体任何一处被动过而包头没跟着改）
        assert_eq!(reason(&good[..good.len() - 3]), format!("包体长度 {} 与包头声明 {} 不符（传输截断或损坏）", good.len() - body_start - 3, good.len() - body_start));
        let mut longer = good.clone();
        longer.push(0);
        assert_eq!(reason(&longer), format!("包体长度 {} 与包头声明 {} 不符（传输截断或损坏）", good.len() - body_start + 1, good.len() - body_start));
        let mut flipped = good.clone();
        *flipped.last_mut().expect("非空") ^= 0x01;
        assert_eq!(reason(&flipped), "包体 SHA-256 校验和不符（内容被改动或损坏）");
        // ③ 包体过短（包头如实声明，过得了前两道）：只有随机数或更短 → 缺少密文；有一点密文但装不下认证标签 → 认证失败
        for length in [0, 1, NONCE_BYTES - 1, NONCE_BYTES] {
            assert_eq!(reason(&package_around(&good[body_start..body_start + length], &pkg_id, "batch")), "包体过短，缺少密文", "包体 {length} 字节");
        }
        for length in [NONCE_BYTES + 1, NONCE_BYTES + TAG_BYTES - 1, NONCE_BYTES + TAG_BYTES, NONCE_BYTES + TAG_BYTES + 1] {
            let short = package_around(&good[body_start..body_start + length], &pkg_id, "batch");
            assert_eq!(reason(&short), "解密认证失败（包被篡改，或两端摆渡口令不一致）", "包体 {length} 字节");
        }
        // ③ 密文被改（篡改者重算了校验和）、认证标签被改、随机数被改、口令不对
        for position in [body_start, body_start + NONCE_BYTES, body_start + NONCE_BYTES + 40, good.len() - 1] {
            let mut body = good[body_start..].to_vec();
            body[position - body_start] ^= 0x80;
            assert_eq!(reason(&package_around(&body, &pkg_id, "batch")), "解密认证失败（包被篡改，或两端摆渡口令不一致）", "改第 {position} 字节");
        }
        assert_eq!(
            open_three_ways(&filename, &good, "另一个口令", &INBOUND_KINDS).expect_err("口令不对"),
            "解密认证失败（包被篡改，或两端摆渡口令不一致）"
        );
        // ③ 认证通过但明文不是本系统的内容：空明文、不是 JSON、缺字段
        for plaintext in [&b""[..], b"not json", b"{\"pkg_id\":\"x\"}"] {
            assert_eq!(reason(&package_around(&sealed_body(plaintext, nonce), &pkg_id, "batch")), "解密后内容不是合法 JSON");
        }
        // ④ 内外不一致：包头的包编号或种类被换掉（包体原样，校验和照样对得上）
        assert_eq!(reason(&package_around(&good[body_start..], "ffffffffffffffffffffffffffffffff", "batch")), "密文内的包编号/种类与包头不一致（包头被替换）");
        assert_eq!(reason(&package_around(&good[body_start..], &pkg_id, "heartbeat")), "密文内的包编号/种类与包头不一致（包头被替换）");
        // ④ 文件名不符
        assert_eq!(open_three_ways("x_batch_other.pkg", &good, PASS, &INBOUND_KINDS).expect_err("改名"), "文件名与包编号不一致（包被改名）");
        assert_eq!(open_three_ways("", &good, PASS, &INBOUND_KINDS).expect_err("改名"), "文件名与包编号不一致（包被改名）");
        // ④ 数据主体不是对象
        let not_object = seal(Kind::Batch, &json!([1, 2]), PASS, created_at, &pkg_id, nonce);
        assert_eq!(reason(&not_object), "包内缺少数据主体");
    }

    #[test]
    fn t72_2_两个拆包函数与改动前对拍_逐字节改与逐长度截() {
        // 把一个小包的每个字节各翻一位、在每个长度上各截一次，三种拆法的结论都要相同（哪道检查先拦、原因怎么写）
        let created_at = DateTime::parse_from_rfc3339("2026-12-21T01:30:00Z").expect("时刻").with_timezone(&Utc);
        let (pkg_id, nonce) = fixed_identity(22);
        let good = seal(Kind::Heartbeat, &json!({"sent_at": "2026-12-21T09:30:00+08:00", "unpacked_records": 3}), PASS, created_at, &pkg_id, nonce);
        let filename = package_filename(&created_at, Kind::Heartbeat, &pkg_id);
        let mut reasons = std::collections::BTreeSet::new();
        let body_start = body_start_of(&good);
        for position in 0..good.len() {
            let mut changed = good.clone();
            changed[position] ^= 0x01;
            match open_three_ways(&filename, &changed, PASS, &INBOUND_KINDS) {
                Err(reason) => {
                    reasons.insert(reason);
                }
                // 包头里的生成时刻不在认证范围内（格式第 2 版一直如此，导入不用它，排序看文件名）：只改到它的包三种拆法都照常解开。
                // 包体里的任何一位被改都必须拒收
                Ok(_) => assert!(position < body_start, "包体第 {position} 字节被改过却解开了"),
            }
        }
        for length in 0..good.len() {
            reasons.insert(open_three_ways(&filename, &good[..length], PASS, &INBOUND_KINDS).expect_err("截断的包都应拒收"));
        }
        // 这样扫下来前两道检查的各种原因都出现过（后两道要重算校验和才到得了，见上一条用例）
        assert!(reasons.iter().any(|r| r.contains("魔数")) && reasons.iter().any(|r| r.contains("包头无法解析")) && reasons.iter().any(|r| r.contains("校验和不符")));
        assert!(reasons.iter().any(|r| r.contains("长度")), "{reasons:?}");
    }

    #[test]
    fn t72_2_超过大小上限的包两个拆包函数都先拒收() {
        // 只看长度，不碰内容：一块全零的内存就够（不会真占这么多物理内存）
        let oversized = vec![0u8; MAX_PACKAGE_BYTES + 1];
        let expected = format!("包大小 {} 字节超过上限 {MAX_PACKAGE_BYTES}", MAX_PACKAGE_BYTES + 1);
        assert_eq!(open_before_ticket_72("x.pkg", &oversized, PASS, &INBOUND_KINDS).expect_err("超上限").0, expected);
        assert_eq!(open_package("x.pkg", &oversized, PASS, &INBOUND_KINDS).expect_err("超上限").0, expected);
        assert_eq!(open_package_owned("x.pkg", oversized, PASS, &INBOUND_KINDS).expect_err("超上限").0, expected);
        // 刚好在上限上的不因大小被拒（往下走到魔数检查）
        let at_limit = vec![0u8; MAX_PACKAGE_BYTES];
        assert_eq!(open_package_owned("x.pkg", at_limit, PASS, &INBOUND_KINDS).expect_err("不是包").0, "不是本系统的摆渡包（魔数不符或结构残缺）");
    }

    #[test]
    fn 原子写入与列目录() {
        let dir = tempfile::tempdir().expect("临时目录");
        let (_, filename, data) = build_package(Kind::Heartbeat, &json!({}), PASS, Utc::now());
        write_atomically(dir.path(), &filename, &data).expect("写入");
        fs::write(dir.path().join("half.pkg.part"), b"x").expect("写入");
        assert_eq!(list_ready_packages(dir.path()), vec![filename]);
    }
    /// 超过上限的包先看大小就拒收，不读进内存；读不出来的是系统错误，不是拒收（工单 #99）。
    #[test]
    fn 读包先看大小() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("big");
        // 空洞文件：只有大小、不占盘
        fs::File::create(&path).and_then(|file| file.set_len(MAX_PACKAGE_BYTES as u64 + 1)).expect("造大文件");
        assert!(read_package(&path).expect("看得到大小").unwrap_err().0.contains("超过上限"));
        fs::write(&path, b"small").expect("写");
        assert_eq!(read_package(&path).expect("读").expect("不超"), b"small");
        assert!(read_package(&dir.path().join("none")).is_err());
    }

    /// 跨卷归档：先落成正式名再删原件；复制不成时原件还在、不留半截文件（工单 #99）。
    #[test]
    fn 跨卷归档_落好才删原件() {
        let dir = tempfile::tempdir().expect("临时目录");
        let (source, archive) = (dir.path().join("a.pkg"), dir.path().join("archive"));
        fs::write(&source, b"data").expect("写");
        assert!(copy_then_remove(&source, &archive, &archive.join("a.pkg")).is_err(), "归档目录不在");
        assert!(source.exists(), "没归成，原件还在");
        fs::create_dir(&archive).expect("建目录");
        copy_then_remove(&source, &archive, &archive.join("a.pkg")).expect("归档");
        assert!(!source.exists());
        assert_eq!(fs::read(archive.join("a.pkg")).expect("读"), b"data");
        assert_eq!(fs::read_dir(&archive).expect("列").count(), 1, "不留半截文件");
    }

    /// 跨卷归档复制到一半出错：归档目录里不能留下顶着正式名的半截包（工单 #99），整库恢复会把它当成完好的包拿去重放。
    /// 用一读就报「输入输出错误」的系统文件当源文件，它也不在同一个卷上。
    #[cfg(target_os = "linux")]
    #[test]
    fn 跨卷归档中途出错_不留顶着正式名的半截包() {
        let dir = tempfile::tempdir().expect("临时目录");
        assert!(!archive_package(Path::new("/proc/self/mem"), dir.path(), "a.pkg"));
        assert_eq!(fs::read_dir(dir.path()).expect("列").count(), 0);
    }
}
