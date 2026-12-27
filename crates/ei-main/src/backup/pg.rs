//! 数据备份的 PostgreSQL 版（工单 #44，并入 #25 问题②「备份点真实性」）。
//!
//! 在双端架构里的位置：主系统（内网）现行的备份实现（备份车道独立进程 `main backup-worker` 执行、网页只登记请求读清单）。
//! 上一级 `backup.rs` 管与数据库无关的部分（设置、定时、清单、请求、保留清理、照片增量同步——本模块沿用 `super::`，不复制）
//! 与备份操作库 `backup_ops.db`（有意用 SQLite）。
//!
//! 方案（需求文档 #44 交付记录「两种备份各管什么」）：
//!   - **逻辑备份（本模块，备份页管）**：按页面设定的时刻，把整库在一个「可重复读、只读」事务里逐表 COPY 导出，
//!     与照片原图/副本、汇总包文件、系统配置一起成一个备份点；恢复时整库回到这个备份点，文件按清单对齐，再重放之后的摆渡包。
//!     这是「回到某个备份点」的唯一入口，数据库与文件同一时点由这里保证。
//!   - **基础备份 + WAL 归档（运维层，deploy/postgres/pitr/）**：给数据库单独做按时间点恢复（如误操作后回到某一分钟），
//!     由运维在数据库服务器上执行；按时间点恢复后照片文件不回退（库里引用的照片都还在），再按摆渡包重放补外网数据。
//!
//! 为什么逻辑备份不用 pg_dump 命令而在程序里 COPY：
//!   - 表结构不从备份里来：恢复时按程序自带、带校验和的迁移清单重建到备份时的版本，再装数据、再迁到最新。
//!     备份目录被人动过手脚，也塞不进触发器、函数等可执行的东西（#25 问题②的另一半）；
//!   - 不依赖备份进程所在机器装与数据库同版本的客户端工具；
//!   - 每张表的行数、每个文件的 SHA-256 记进备份说明，校验与对账都按表。
//!
//! 一致性：所有表在同一个快照里导出（REPEATABLE READ + READ ONLY），期间网页与后台照常读写，导出不拿写锁、不挡任何人。
//! 导出用应用账号（它对所有表有 SELECT），不需要额外权限；恢复写回要迁移账号（见 restore/pg.rs）。
//!
//! 备份点目录（照片等文件的放法见上一级，这里是库的部分）：
//!   <备份点>/pg/<schema>.<表>.copy.gz   每张表一个文件，COPY 文本格式（一行一条记录）gzip 压缩
//!   <备份点>/manifest.json               format = 2；database = "postgresql"；pg 节记表清单、列、行数、表结构版本、快照时刻与 WAL 位置
//!   <备份点>/manifest.sig                对 manifest.json 原文的 Ed25519 签名（#25 问题②）
//!
//! 签名（#25 问题②；项目方 2026-12-22 定用 Ed25519：签与验是两把密钥，拿到公钥能验签的人造不出签名）：
//!   - 私钥只用来签：环境变量 MAIN_BACKUP_KEY_FILE 指向私钥文件，只给备份进程读；不进备份范围、不进备份目录。
//!     没设时用数据目录下 backup-signing-ed25519.key（首次备份自动生成）。旁边同时写一份「私钥文件名.pub」公钥，可随备份分发。
//!   - 公钥只用来验：本机私钥对应的公钥总是认；另可用 MAIN_BACKUP_PUBLIC_KEY_FILE 指定一份公钥清单（一行一把），
//!     换机恢复、私钥丢失或更换后，靠原来的公钥照样能验旧备份，不必把私钥带到别的机器。
//!   - 边界：备份进程本身持有私钥，它所在的账号被攻破仍能签出新备份；防的是只能写备份目录、或只拿到公钥的人。
//!   缺签名、签名不对、签名算法不认识、签名用的密钥不受信的备份点不进可恢复清单，恢复前再验一遍。

use super::*;
use crate::durable_fs::{replace_durably, sync_dir, sync_filesystem};
use crate::pg::PgMigration;
use postgres::{Client, IsolationLevel};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

/// 备份说明格式版本。
pub const PG_MANIFEST_FORMAT: i64 = 2;
/// 备份说明里的数据库种类。
pub const DATABASE_KIND: &str = "postgresql";
/// 逐表导出文件所在子目录。
pub const PG_DIR: &str = "pg";
/// 备份说明签名文件名。
pub const SIGNATURE_FILE: &str = "manifest.sig";
/// 备份目录里随备份存的公钥清单（#87 ①）：主机整个坏掉时靠它验旧备份。格式同 MAIN_BACKUP_PUBLIC_KEY_FILE（一行一把，# 开头是说明）。
/// 程序**不自动信任**它——能写备份目录的人就能往里加公钥，自动认等于没签；要由人把编号与事先抄下的核对过，拷到本机再指定。
pub const BACKUP_PUBLIC_KEYS_FILE: &str = "backup-public-keys.txt";
/// 签名算法标记（写进签名文件，换算法时据此区分）。
pub const SIGNATURE_ALGORITHM: &str = "ed25519";
/// 没设 MAIN_BACKUP_KEY_FILE 时的默认私钥文件名（数据目录下，不在备份范围里）。
pub const DEFAULT_KEY_FILE: &str = "backup-signing-ed25519.key";
/// 私钥、公钥文件里每把密钥的前缀：两种文件拿混了、或误用别的密钥时能当场认出来。
const PRIVATE_KEY_PREFIX: &str = "ed25519-private:";
const PUBLIC_KEY_PREFIX: &str = "ed25519-public:";
/// Ed25519 私钥种子与公钥的长度（字节，RFC 8032 规定都是 32）。
const KEY_BYTES: usize = 32;
/// 备份的 schema：业务表在 public，照片指纹在 fingerprints（#41 并入同库）。
pub const BACKUP_SCHEMAS: [&str; 2] = ["public", "fingerprints"];
/// 不按数据导出的表：迁移记录由恢复时按程序迁移清单重建（版本与校验和记在备份说明里）。
pub const SKIPPED_TABLES: [&str; 1] = ["schema_migrations"];

// ---------------------------------------------------------------------------------------------
// 签名密钥与签名（#25 问题②）
// ---------------------------------------------------------------------------------------------

/// 签名私钥与受信公钥的位置。
#[derive(Debug, Clone)]
pub struct KeyLocation {
    /// 私钥文件（MAIN_BACKUP_KEY_FILE 指定，没设则在数据目录下）
    pub path: PathBuf,
    /// 部署方另外指定的受信公钥清单（MAIN_BACKUP_PUBLIC_KEY_FILE）
    pub public_file: Option<PathBuf>,
}

/// 密钥在哪：私钥 MAIN_BACKUP_KEY_FILE（没设则数据目录下默认文件），受信公钥清单 MAIN_BACKUP_PUBLIC_KEY_FILE（可不设）。
pub fn key_location(config: &MainConfig) -> KeyLocation {
    let from_env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|path| !path.trim().is_empty())
            .map(|path| PathBuf::from(path.trim()))
    };
    KeyLocation {
        path: from_env("MAIN_BACKUP_KEY_FILE")
            .unwrap_or_else(|| config.data_dir.join(DEFAULT_KEY_FILE)),
        public_file: from_env("MAIN_BACKUP_PUBLIC_KEY_FILE"),
    }
}

/// 私钥旁边那份公钥文件：私钥文件全名后加 .pub（不替换扩展名，免得与私钥文件重名）。
pub fn public_key_path(private: &Path) -> PathBuf {
    let mut name = private.as_os_str().to_owned();
    name.push(".pub");
    PathBuf::from(name)
}

/// 签名用的私钥（只有生成备份时用）。
pub struct SigningKey(Ed25519KeyPair);

impl SigningKey {
    /// 对应的公钥。
    pub fn public(&self) -> VerifyKey {
        VerifyKey(self.0.public_key().as_ref().to_vec())
    }
}

/// 验签用的公钥。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyKey(Vec<u8>);

impl VerifyKey {
    /// 公钥编号：公钥 SHA-256 的前 16 位十六进制。写进签名文件，验签时据此找是哪一把。
    pub fn id(&self) -> String {
        hex::encode(Sha256::digest(&self.0))[..16].to_string()
    }
}

/// 解一把密钥：前缀 + 32 字节十六进制。不合格式返回 None（不把内容写进错误信息，免得私钥进日志）。
fn parse_key(text: &str, prefix: &str) -> Option<Vec<u8>> {
    hex::decode(text.trim().strip_prefix(prefix)?.trim())
        .ok()
        .filter(|bytes| bytes.len() == KEY_BYTES)
}

/// 读私钥。文件不存在或格式不对返回错误，不在这里自动生成。
pub fn load_signing_key(location: &KeyLocation) -> anyhow::Result<SigningKey> {
    let path = location.path.display();
    let text = std::fs::read_to_string(&location.path)
        .with_context(|| format!("读不到备份签名私钥 {path}"))?;
    let seed = parse_key(&text, PRIVATE_KEY_PREFIX).with_context(|| {
        format!(
            "{path} 不是 Ed25519 备份签名私钥：请把它移走或让 MAIN_BACKUP_KEY_FILE 指向新的文件名，下次备份会自动生成"
        )
    })?;
    Ed25519KeyPair::from_seed_unchecked(&seed)
        .map(SigningKey)
        .map_err(|_| anyhow::anyhow!("备份签名私钥 {path} 不可用"))
}

/// 生成备份时取私钥：文件不存在就生成一把（权限只给本账号），已存在照常读；旁边的公钥文件缺了或对不上就补写。
pub fn load_or_create_key(location: &KeyLocation) -> anyhow::Result<SigningKey> {
    let public_path = public_key_path(&location.path);
    if !location.path.exists() {
        let seed: [u8; KEY_BYTES] = rand::random();
        if let Some(parent) = location.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_private(
            &location.path,
            &format!("{PRIVATE_KEY_PREFIX}{}\n", hex::encode(seed)),
        )?;
        tracing::warn!(
            "[备份] 已生成备份签名私钥 {}：请把公钥 {} 随备份另存一份，换机恢复只要公钥",
            location.path.display(),
            public_path.display()
        );
    } else {
        let _ = ei_core::security::tighten_secret_file(&location.path);
    }
    let key = load_signing_key(location)?;
    let public_text = format!("{PUBLIC_KEY_PREFIX}{}\n", hex::encode(key.public().0));
    if std::fs::read_to_string(&public_path).ok().as_deref() != Some(public_text.as_str())
        && let Err(error) = std::fs::write(&public_path, &public_text)
    {
        // 私钥放在只读挂载里时写不了公钥：不影响备份，提示一声
        tracing::warn!("[备份] 写不了公钥文件 {}：{error}", public_path.display());
    }
    Ok(key)
}

/// 一份公钥清单的内容 → 公钥；不合格式的行返回错误（行号从 1 起）。
fn parse_public_keys(text: &str) -> Result<Vec<VerifyKey>, usize> {
    text.lines()
        .enumerate()
        // 空行与 # 开头的说明行跳过，方便部署方注明每把公钥是哪台机器的
        .filter(|(_, line)| !line.trim().is_empty() && !line.trim().starts_with('#'))
        .map(|(index, line)| {
            parse_key(line, PUBLIC_KEY_PREFIX)
                .map(VerifyKey)
                .ok_or(index + 1)
        })
        .collect()
}

/// 把这次签名用的公钥存进备份目录的公钥清单（已在清单里就不动）；换过私钥的往后追加，旧备份还要靠旧公钥验。
pub fn publish_public_key(location: &Path, key: &VerifyKey) -> anyhow::Result<()> {
    let file = location.join(BACKUP_PUBLIC_KEYS_FILE);
    let mut text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        // 读不出来不能当成没有：那样会重写一份，把以前的公钥全冲掉，旧备份就再也验不了
        Err(error) => return Err(anyhow::Error::from(error).context(format!("读备份目录里的公钥清单 {}", file.display()))),
    };
    let line = format!("{PUBLIC_KEY_PREFIX}{}", hex::encode(&key.0));
    if text.lines().any(|existing| existing.trim() == line) {
        return Ok(());
    }
    if text.is_empty() {
        text = "# 备份验签公钥，换机恢复用。先把编号与事先抄下的核对，一致再拷到本机，用 MAIN_BACKUP_PUBLIC_KEY_FILE 指向拷贝。\n".into();
    }
    text += &format!("# 编号 {}，{} 起用\n{line}\n", key.id(), now_text().chars().take(10).collect::<String>());
    replace_durably(&file, text.as_bytes())
        .with_context(|| format!("写备份目录里的公钥清单 {}", file.display()))
}

/// 备份目录里存着本机还不认的公钥时，说清楚怎么用（换机恢复第一步常卡在这里）；都认得、或没有清单返回 None。
pub fn untrusted_key_hint(location: &Path, trusted: &[VerifyKey]) -> Option<String> {
    let file = location.join(BACKUP_PUBLIC_KEYS_FILE);
    let stored = parse_public_keys(&std::fs::read_to_string(&file).ok()?).ok()?;
    let unknown: Vec<String> = stored.iter().filter(|key| !trusted.contains(key)).map(VerifyKey::id).collect();
    (!unknown.is_empty()).then(|| {
        format!(
            "备份目录里存着本机还不认的公钥（编号 {}）：请与原机「备份与恢复」页上抄下的公钥编号核对，一致的话把 {} 拷到本机，让 MAIN_BACKUP_PUBLIC_KEY_FILE 指向拷贝，再执行一次",
            unknown.join("、"),
            file.display()
        )
    })
}

/// 验签认哪些公钥：本机私钥对应的那把（有私钥时），加上 MAIN_BACKUP_PUBLIC_KEY_FILE 里列的。
/// 指定了公钥清单却读不出、或里面有不合格式的行，直接报错，不悄悄少认一把。
pub fn load_verify_keys(location: &KeyLocation) -> anyhow::Result<Vec<VerifyKey>> {
    let mut keys = Vec::new();
    if location.path.exists() {
        keys.push(load_signing_key(location)?.public());
    }
    if let Some(file) = &location.public_file {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("读不到备份验签公钥清单 {}", file.display()))?;
        keys.extend(parse_public_keys(&text).map_err(|line| {
            anyhow::anyhow!(
                "备份验签公钥清单 {} 第 {line} 行不是 Ed25519 公钥（应以 {PUBLIC_KEY_PREFIX} 开头）",
                file.display()
            )
        })?);
    }
    anyhow::ensure!(
        !keys.is_empty(),
        "没有可用的备份验签公钥：本机没有私钥 {}，也没用 MAIN_BACKUP_PUBLIC_KEY_FILE 指定公钥（换机恢复请把原机的 .pub 公钥文件带来并指向它）",
        location.path.display()
    );
    Ok(keys)
}

/// 写只有本账号可读的文件（unix 上 0600；Windows 靠目录权限）。
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all() // 落盘：断电后私钥若成了空文件，之后的备份都签不了名
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
}

/// 对备份说明原文签名，写出 manifest.sig（三行：算法、公钥编号、签名）。
pub fn sign_manifest(directory: &Path, key: &SigningKey) -> anyhow::Result<()> {
    let manifest = std::fs::read(directory.join(MANIFEST_FILE))?;
    let signature = hex::encode(key.0.sign(&manifest));
    std::fs::write(
        directory.join(SIGNATURE_FILE),
        format!(
            "{SIGNATURE_ALGORITHM}\n{}\n{signature}\n",
            key.public().id()
        ),
    )?;
    Ok(())
}

/// 只看签名文件里的算法与公钥编号：认得就返回（用来验的公钥, 签名原文）。文件只有三行，备份清单每轮核对都读得起；
/// 说明有没有被改过要 [`signature_problem`] 才看得出。
fn signature_header<'a>(
    directory: &Path,
    keys: &'a [VerifyKey],
) -> Result<(&'a VerifyKey, String), String> {
    let text = std::fs::read_to_string(directory.join(SIGNATURE_FILE)).map_err(|_| {
        format!("缺签名文件 {SIGNATURE_FILE}（不是本系统生成的备份，或生成于启用签名之前），不可恢复")
    })?;
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let (Some(algorithm), Some(signed_key), Some(signature)) =
        (lines.first(), lines.get(1), lines.get(2))
    else {
        return Err("签名文件格式不对，不可恢复".into());
    };
    if *algorithm != SIGNATURE_ALGORITHM {
        return Err(format!("签名算法 {algorithm} 不认识，不可恢复"));
    }
    // 编号只用来挑公钥和写提示，是否可信只看签名本身
    let Some(key) = keys.iter().find(|key| key.id() == *signed_key) else {
        let known: Vec<String> = keys.iter().map(VerifyKey::id).collect();
        return Err(format!(
            "签名用的密钥（编号 {signed_key}）不在本机认可的公钥里（{}），不可恢复；换机恢复请用 MAIN_BACKUP_PUBLIC_KEY_FILE 指定原机的公钥",
            known.join("、")
        ));
    };
    Ok((key, signature.to_string()))
}

/// 验备份说明的签名：通过返回 None，不通过返回原因。
pub fn signature_problem(directory: &Path, keys: &[VerifyKey]) -> Option<String> {
    let (key, signature) = match signature_header(directory, keys) {
        Ok(found) => found,
        Err(problem) => return Some(problem),
    };
    let Ok(manifest) = std::fs::read(directory.join(MANIFEST_FILE)) else {
        return Some(format!("备份说明 {MANIFEST_FILE} 读不出"));
    };
    let genuine = hex::decode(signature).is_ok_and(|signature| {
        UnparsedPublicKey::new(&ED25519, &key.0)
            .verify(&manifest, &signature)
            .is_ok()
    });
    (!genuine).then(|| "备份说明与签名不符（备份点被改动过），不可恢复".into())
}

// ---------------------------------------------------------------------------------------------
// 逐表导出（一个快照）
// ---------------------------------------------------------------------------------------------

/// 导出的一张表。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DumpTable {
    /// schema（public / fingerprints）
    pub schema: String,
    /// 表名
    pub name: String,
    /// 导出的列（按表里的顺序）；恢复时按列名装，列顺序变了也不错位
    pub columns: Vec<String>,
    /// 行数
    pub rows: u64,
    /// 备份点里的文件（相对路径，/ 分隔）
    pub file: String,
}

impl DumpTable {
    /// 写进 SQL 的限定表名（schema 与表名都加引号）。
    pub fn qualified(&self) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(&self.name))
    }

    /// 写进 SQL 的列清单。
    pub fn column_list(&self) -> String {
        self.columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 整库导出的说明（写进 manifest.json 的 pg 节）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpInfo {
    /// 导出时库的表结构版本：[(版本号, 迁移 SQL 校验和)]，恢复时据此按程序迁移清单重建到同一版本
    pub schema_versions: Vec<(i64, String)>,
    /// 各表
    pub tables: Vec<DumpTable>,
    /// 快照时刻（数据库服务器时间，文本）：数据库的恢复点
    pub snapshot_time: String,
    /// 快照时的 WAL 位置（与运维层按时间点恢复对照用）
    pub wal_lsn: String,
    /// 数据库服务器版本
    pub server_version: String,
}

impl DumpInfo {
    /// 全部表的行数合计。
    pub fn total_rows(&self) -> u64 {
        self.tables.iter().map(|t| t.rows).sum()
    }
}

/// SQL 标识符加双引号（表名、列名都来自库的目录表，这里只防特殊字符）。
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 统计写过的换行数（COPY 文本格式一行一条记录，字段里的换行已转义成 \n，所以换行数就是行数）。
struct CountingWriter<W: Write> {
    inner: W,
    newlines: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.newlines += buffer[..written].iter().filter(|b| **b == b'\n').count() as u64;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// 要导出的表与列（按 schema、表名排序）。
fn list_tables(
    client: &mut impl postgres::GenericClient,
) -> anyhow::Result<Vec<(String, String, Vec<String>)>> {
    let schemas: Vec<String> = BACKUP_SCHEMAS.iter().map(|s| s.to_string()).collect();
    let skipped: Vec<String> = SKIPPED_TABLES.iter().map(|s| s.to_string()).collect();
    let rows = client.query(
        "SELECT n.nspname, c.relname,
                array_agg(a.attname::text ORDER BY a.attnum) FILTER (WHERE a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = '')
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_attribute a ON a.attrelid = c.oid
          WHERE n.nspname = ANY($1) AND c.relkind IN ('r', 'p') AND NOT (n.nspname = 'public' AND c.relname = ANY($2))
          GROUP BY n.nspname, c.relname
          ORDER BY n.nspname, c.relname",
        &[&schemas, &skipped],
    )?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get::<_, Option<Vec<String>>>(2).unwrap_or_default(),
            )
        })
        .collect())
}

/// 库里已执行的迁移（版本号、校验和）。
pub fn applied_versions(
    client: &mut impl postgres::GenericClient,
) -> anyhow::Result<Vec<(i64, String)>> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('public.schema_migrations') IS NOT NULL",
            &[],
        )?
        .get(0);
    if !exists {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT version, checksum FROM schema_migrations ORDER BY version",
            &[],
        )?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect())
}

/// 把整库导出到 `<target>/pg/`：一个「可重复读、只读」事务里逐表 COPY，所有表同一个快照；期间别人照常读写。
/// `progress` 每导完一张表调一次（参数是表名），备份进程用它报心跳。返回导出说明（写进备份说明的 pg 节）。
pub fn dump_database(
    client: &mut Client,
    target: &Path,
    mut progress: impl FnMut(&str),
) -> anyhow::Result<DumpInfo> {
    std::fs::create_dir_all(target.join(PG_DIR))?;
    let mut transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    // 快照在事务里第一条语句时取定；时刻与 WAL 位置在同一条语句里取，就是这份备份的数据库恢复点
    let head = transaction.query_one(
        "SELECT now()::text, pg_current_wal_lsn()::text, current_setting('server_version')",
        &[],
    )?;
    let (snapshot_time, wal_lsn, server_version): (String, String, String) =
        (head.get(0), head.get(1), head.get(2));
    let schema_versions = applied_versions(&mut transaction)?;
    anyhow::ensure!(
        !schema_versions.is_empty(),
        "库里还没有建表（schema_migrations 不存在或为空），没有可备份的数据"
    );
    let mut tables = Vec::new();
    for (schema, name, columns) in list_tables(&mut transaction)? {
        let file = format!("{PG_DIR}/{schema}.{name}.copy.gz");
        let mut table = DumpTable {
            schema,
            name,
            columns,
            rows: 0,
            file,
        };
        let output = std::fs::File::create(file_path(target, &table.file))?;
        let mut writer = CountingWriter {
            inner: flate2::write::GzEncoder::new(output, flate2::Compression::fast()),
            newlines: 0,
        };
        let mut reader = transaction.copy_out(&format!(
            "COPY {} ({}) TO STDOUT",
            table.qualified(),
            table.column_list()
        ))?;
        std::io::copy(&mut reader, &mut writer)
            .with_context(|| format!("导出表 {}", table.qualified()))?;
        drop(reader);
        table.rows = writer.newlines;
        writer.inner.finish()?.sync_all()?;
        progress(&table.name);
        tables.push(table);
    }
    transaction.commit()?;
    Ok(DumpInfo {
        schema_versions,
        tables,
        snapshot_time,
        wal_lsn,
        server_version,
    })
}

/// 备份点里一个相对路径（/ 分隔）对应的文件。
pub fn file_path(directory: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(directory.to_path_buf(), |p, part| p.join(part))
}

/// 完整校验用：逐个解压导出文件数行数，与说明里的行数对照。返回问题清单（空 = 通过）。
pub fn dump_row_problems(directory: &Path, info: &DumpInfo) -> Vec<String> {
    let mut problems = Vec::new();
    for table in &info.tables {
        let counted = std::fs::File::open(file_path(directory, &table.file))
            .map_err(anyhow::Error::from)
            .and_then(|file| {
                let mut reader = std::io::BufReader::new(flate2::read::GzDecoder::new(file));
                let mut count = 0u64;
                let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
                loop {
                    let read = reader.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    count += buffer[..read].iter().filter(|b| **b == b'\n').count() as u64;
                }
                Ok(count)
            });
        match counted {
            Ok(rows) if rows == table.rows => {}
            Ok(rows) => problems.push(format!(
                "{} 行数 {rows} 与备份说明的 {} 不符",
                table.file, table.rows
            )),
            Err(error) => problems.push(format!("{} 解压不了：{error:#}", table.file)),
        }
    }
    problems
}

/// 备份时的表结构版本是否能由本程序重建：每个版本都在程序的迁移清单里且校验和一致、从第 1 版起逐个递增。
/// 不能重建返回原因（备份来自更新的程序、或迁移被改过）。
/// 允许缺号（#36）：迁移号由各工单开工时在需求文档登记、并行开发，先合并的可能是后登记的号（如第 3 版先于第 2 版上线）；
/// 迁移入口按版本号顺序补跑库里没有的版本，所以缺号的备份恢复后照样能补齐。
pub fn schema_problem(versions: &[(i64, String)], migrations: &[PgMigration]) -> Option<String> {
    let mut previous = 0;
    for (index, (version, stored)) in versions.iter().enumerate() {
        if *version <= previous || (index == 0 && *version != 1) {
            return Some(format!(
                "备份里的表结构版本顺序不对（第 {} 个是第 {version} 版）",
                index + 1
            ));
        }
        previous = *version;
        let Some(migration) = migrations.iter().find(|m| m.version == *version) else {
            return Some(format!(
                "备份来自更新的程序（表结构第 {version} 版本程序没有），请用不早于备份时的程序恢复"
            ));
        };
        if crate::pg::migrate::checksum(migration.sql) != *stored {
            return Some(format!(
                "备份里表结构第 {version} 版的校验和与本程序的迁移不一致，不可恢复"
            ));
        }
    }
    if versions.is_empty() {
        return Some("备份说明里没有表结构版本".into());
    }
    None
}

// ---------------------------------------------------------------------------------------------
// 备份编排（PostgreSQL 版）
// ---------------------------------------------------------------------------------------------

/// 备份与恢复要调的后台侧动作，由 [`crate::main_side`] 用业务函数实现（`store::pg` 的通知与审计、
/// `worker` 的任务队列与导入车道、`config_publish`）；测试里用记录调用的假实现。
/// 这些动作都不在备份车道的写事务里：通知与审计各自是一个短写事务，重放由导入车道按它自己的规矩写库。
pub trait MainSide {
    /// 写一条主系统内通知；handled_note 给了就直接记为已处理（备份成功也进通知清单，但不挂「待处理」）。
    /// 主库写不进时只记日志，不让备份失败。
    fn notify(
        &self,
        kind: &str,
        title: &str,
        detail: &str,
        dedupe_key: &str,
        handled_note: Option<&str>,
    );
    /// 整库写回之后：备份点里停在「执行中」的任务放回待处理，写「恢复数据」审计。
    fn after_database_restored(&self, actor: &str, audit_detail: &str) -> anyhow::Result<()>;
    /// 重放归档时刻不早于 since_epoch 的已导入摆渡包，把导入车道处理到空，返回按条计数。
    fn replay_archived(&self, since_epoch: f64) -> anyhow::Result<crate::restore::ReplayCounts>;
    /// 只登记重放任务（归档时刻不早于 since_epoch 的包），由常驻后台的导入车道照常处理，不等做完；返回包数（#87 ②）。
    fn enqueue_replay(&self, since_epoch: f64, actor: &str) -> anyhow::Result<usize>;
    /// 重新下发采集端配置包（有变化才发）。
    fn publish_collector_config(&self) -> anyhow::Result<()>;
}

/// PostgreSQL 版备份与恢复的执行者：主系统配置、数据库连接参数、后台侧动作。只由备份进程（或命令行）持有。
pub struct PgBackup<'a> {
    /// 主系统配置（数据目录、照片目录等）
    pub config: &'a MainConfig,
    /// 数据库连接参数：导出用应用账号；恢复写回要迁移账号（MAIN_PG_MIGRATE_URL 只给备份进程）
    pub pg: &'a crate::pg::PgConfig,
    /// 后台侧动作
    pub side: &'a dyn MainSide,
}

/// 备份车道连库时连接名的开头，后面跟用途（dump 导出、restore 写回等）。数据库健康检查靠它认出「长事务是备份」。
pub const CONNECTION_PREFIX: &str = "equip-main-backup-";

/// 备份车道自己的连接：后台口径的等锁上限，不设语句上限（大表导出、整库写回一条语句可能很久）。
pub(crate) fn connect(
    base: &postgres::Config,
    pg: &crate::pg::PgConfig,
    purpose: &str,
) -> anyhow::Result<Client> {
    let mut config = base.clone();
    let mut settings = pg.background.clone();
    settings.application_name = format!("{CONNECTION_PREFIX}{purpose}");
    settings.statement_timeout = None;
    crate::pg::apply_session(&mut config, &settings);
    config
        .connect(postgres::NoTls)
        .with_context(|| format!("备份进程连 PostgreSQL（{purpose}）"))
}

/// 备份说明里的 pg 节。
pub fn manifest_info(manifest: &Value) -> anyhow::Result<DumpInfo> {
    anyhow::ensure!(
        manifest["database"].as_str() == Some(DATABASE_KIND),
        "备份说明里写的不是 PostgreSQL 主库的备份，不能恢复"
    );
    serde_json::from_value(manifest["pg"].clone()).context("备份说明里的 pg 节读不出")
}

/// 校验一个 PostgreSQL 版备份点，返回问题清单（空 = 通过）：先验签名（不过就不再往下看），再核对
/// 说明里每个文件的大小与 SHA-256、照片等文件在内容区里齐全；每张表的导出文件都须列在说明里（受签名保护）；
/// full=true 时照片逐个重算校验和，导出文件逐个解压数行数。
pub fn verify_snapshot(
    directory: &Path,
    location: &Path,
    keys: &[VerifyKey],
    full: bool,
    repair: &dyn Fn(&TreeEntry) -> bool,
) -> Vec<String> {
    if let Some(problem) = signature_problem(directory, keys) {
        return vec![problem];
    }
    let manifest = match read_manifest(directory) {
        Ok(manifest) => manifest,
        Err(error) => return vec![format!("备份说明 {MANIFEST_FILE} 读不出：{error}")],
    };
    let info = match manifest_info(&manifest) {
        Ok(info) => info,
        Err(error) => return vec![format!("{error:#}")],
    };
    let listed: HashSet<&str> = manifest["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["name"].as_str())
        .collect();
    let unlisted: Vec<&str> = info
        .tables
        .iter()
        .map(|t| t.file.as_str())
        .filter(|f| !listed.contains(f))
        .collect();
    if !unlisted.is_empty() {
        return vec![format!(
            "导出文件没有列在备份说明的文件清单里：{}",
            unlisted.join("、")
        )];
    }
    let mut problems = super::verify_snapshot(directory, location, full, repair);
    if problems.is_empty() && full {
        problems.extend(dump_row_problems(directory, &info));
    }
    problems
}

/// 备份目录里签名不认、没登记进清单的备份点：编号 → 原因。
pub type RefusedSnapshots = std::collections::HashMap<String, String>;

impl PgBackup<'_> {
    /// 生成一个备份点（PostgreSQL 版）。失败不返回错误（原因记进清单并发通知），调用方看 ok。
    /// 整库在一个快照里逐表导出，最后对备份说明签名：
    /// 导出 → 复制系统配置 → 照片等文件增量同步 → 写说明（含每个文件的校验和、每张表的行数）→ 签名 → 全部落盘 → 立即校验 →
    /// 校验通过才把目录从「.partial」改名为正式备份点 → 清理过期备份。导出期间不拿写锁，网页与后台照常读写。
    pub fn create_backup(
        &self,
        trigger: &str,
        actor: &str,
        prune: bool,
        protect: &[String],
    ) -> anyhow::Result<BackupOutcome> {
        let config = self.config;
        let ops = open_ops(config)?;
        let settings = load_settings(&ops, config)?;
        let location = settings.backup_dir.clone();
        let started_epoch = epoch_now();
        let started_at = now_text();
        let backup_id = new_backup_id(&ops, &location, trigger)?;
        ops.execute(
            "INSERT INTO backup_runs(id, trigger, requested_by, started_at, started_epoch, state, location) VALUES (?,?,?,?,?,?,?)",
            params![backup_id, trigger, actor, started_at, started_epoch, RUN_RUNNING, location.display().to_string()],
        )?;
        let final_dir = snapshot_dir(&location, &backup_id);
        let work_dir = location
            .join(SNAPSHOTS_DIR)
            .join(format!("{backup_id}{PARTIAL_SUFFIX}"));
        let produced = (|| -> anyhow::Result<(u64, u64, u64, DumpInfo)> {
            if let Some(problem) = disk::problem(&ops, &location)? {
                anyhow::bail!("{problem}");
            }
            // 备份目录及快照子目录统一设 0700（#31 第 6 条），防同机其他非特权账号读取备份文件
            ei_core::security::ensure_private_dir(&location)
                .with_context(|| format!("建备份目录 {}", location.display()))?;
            disk::adopt(&ops, &location)?;
            ei_core::security::ensure_private_dir(&location.join(SNAPSHOTS_DIR))?;
            ei_core::security::ensure_private_dir(&work_dir)
                .with_context(|| format!("建备份目录 {}", work_dir.display()))?;
            let key = load_or_create_key(&key_location(config))?;
            publish_public_key(&location, &key.public())?;
            set_state(&ops, STATE_PUBLIC_KEY_ID, &key.public().id())?;
            let mut client = connect(&self.pg.app, self.pg, "dump")?;
            let info = dump_database(&mut client, &work_dir, |_| {
                let _ = heartbeat(&ops); // 大库导出可能很久：每导完一张表报一次心跳，页面不误报「未在运行」
            })
            .context("导出数据库")?;
            drop(client);
            let mut files = Vec::new();
            for table in &info.tables {
                files.push(snapshot_file_entry(&work_dir, &table.file, "数据库表")?);
            }
            ei_core::security::ensure_private_dir(&work_dir.join(CONFIG_DIR))?;
            for (name, role, source) in config_sources(config) {
                if source.is_file() {
                    std::fs::copy(&source, work_dir.join(CONFIG_DIR).join(name))?;
                    files.push(snapshot_file_entry(
                        &work_dir,
                        &format!("{CONFIG_DIR}/{name}"),
                        role,
                    )?);
                }
            }
            let settings_json = json!({
                "enabled": settings.enabled, "frequency": settings.frequency, "weekday": settings.weekday, "time": settings.time_text,
                "retention_days": settings.retention_days, "archive_retention_days": settings.archive_retention_days,
                "backup_dir": settings.configured_dir,
            });
            std::fs::write(
                work_dir.join(CONFIG_DIR).join("backup_settings.json"),
                serde_json::to_string_pretty(&settings_json)?,
            )?;
            files.push(snapshot_file_entry(
                &work_dir,
                &format!("{CONFIG_DIR}/backup_settings.json"),
                "备份设置",
            )?);
            let (file_count, tree_bytes, new_bytes) =
                sync_trees(&ops, config, &location, &work_dir)?;
            files.push(snapshot_file_entry(
                &work_dir,
                TREE_LIST_FILE,
                "照片等文件清单",
            )?);
            let snapshot_bytes: u64 = files.iter().map(|f| f["size"].as_u64().unwrap_or(0)).sum();
            let trees: serde_json::Map<String, Value> = file_trees(config)
                .into_iter()
                .map(|(tree, _, mode)| (tree.to_string(), json!({"restore": mode})))
                .collect();
            let manifest = json!({
                "format": PG_MANIFEST_FORMAT, "database": DATABASE_KIND, "backup_id": backup_id, "trigger": trigger,
                "trigger_name": trigger_name(trigger), "requested_by": actor, "started_at": started_at, "started_epoch": started_epoch,
                "finished_at": now_text(), "files": files, "trees": trees, "file_count": file_count,
                "total_bytes": snapshot_bytes + tree_bytes, "pg": info,
            });
            std::fs::write(
                work_dir.join(MANIFEST_FILE),
                serde_json::to_string_pretty(&manifest)?,
            )?;
            sign_manifest(&work_dir, &key)?;
            // 全部写完、改名入位之前落盘：清单里一旦写了「成功」，断电重启后这份备份就必须真的在、内容完整
            sync_filesystem(&location).with_context(|| format!("把备份写到盘上 {}", location.display()))?;
            let problems = verify_snapshot(&work_dir, &location, &[key.public()], false, &|_| false);
            anyhow::ensure!(
                problems.is_empty(),
                "生成后校验不通过：{}",
                problems.join("；")
            );
            std::fs::rename(&work_dir, &final_dir)?;
            sync_dir(&location.join(SNAPSHOTS_DIR))?;
            Ok((
                file_count,
                snapshot_bytes + tree_bytes,
                snapshot_bytes + new_bytes,
                info,
            ))
        })();
        match produced {
            Err(error) => {
                let reason = format!("{error:#}");
                let _ = remove_path(&work_dir);
                ops.execute(
                    "UPDATE backup_runs SET state=?, finished_at=?, detail=? WHERE id=?",
                    params![
                        RUN_FAILED,
                        now_text(),
                        reason.chars().take(1000).collect::<String>(),
                        backup_id
                    ],
                )?;
                tracing::warn!("[备份] {backup_id} 失败：{reason}");
                self.side.notify(
                    NOTICE_BACKUP_FAILED,
                    &format!("{}备份失败", trigger_name(trigger)),
                    &format!(
                        "备份 {backup_id}（落点 {}）失败：{reason}。请检查备份目录是否可写、磁盘空间是否足够、数据库是否连得上。",
                        location.display()
                    ),
                    &format!("备份:{backup_id}"),
                    None,
                );
                Ok(BackupOutcome {
                    ok: false,
                    backup_id,
                    summary: reason,
                })
            }
            Ok((file_count, total, new, info)) => {
                ops.execute(
                    "UPDATE backup_runs SET state=?, finished_at=?, total_bytes=?, new_bytes=?, file_count=?, verify_state=?, verified_at=?, verify_detail=? WHERE id=?",
                    params![
                        RUN_OK,
                        now_text(),
                        total as i64,
                        new as i64,
                        file_count as i64,
                        VERIFY_PASSED,
                        now_text(),
                        "生成后自动校验通过（签名、导出文件校验和、照片等文件齐全）",
                        backup_id
                    ],
                )?;
                let summary = format!(
                    "备份 {backup_id} 完成：数据库 {} 张表 {} 行（快照时刻 {}），共 {}，本次新写入 {}，照片等文件 {file_count} 个，落点 {}，生成后校验通过。",
                    info.tables.len(),
                    info.total_rows(),
                    info.snapshot_time.chars().take(19).collect::<String>(),
                    format_bytes(Some(total as i64)),
                    format_bytes(Some(new as i64)),
                    location.display()
                );
                tracing::info!("[备份] {summary}");
                self.side.notify(
                    NOTICE_BACKUP_OK,
                    &format!("{}备份成功", trigger_name(trigger)),
                    &summary,
                    &format!("备份:{backup_id}"),
                    Some("备份成功，无需处理"),
                );
                set_state(&ops, STATE_OWED_BACKUP, "0")?;
                if prune {
                    prune_expired(config, &settings, protect)?;
                }
                Ok(BackupOutcome {
                    ok: true,
                    backup_id,
                    summary,
                })
            }
        }
    }

    /// 校验一个清单里的备份点并把结果记进清单（PostgreSQL 版：含验签）。
    pub fn verify_backup(&self, backup_id: &str, full: bool) -> anyhow::Result<Vec<String>> {
        let ops = open_ops(self.config)?;
        let Some(run) =
            find_run(&ops, backup_id)?.filter(|r| r.state == RUN_OK || r.state == RUN_MISSING)
        else {
            return Ok(vec![format!("备份 {backup_id} 不在可用备份清单里")]);
        };
        let location = PathBuf::from(&run.location);
        let directory = snapshot_dir(&location, backup_id);
        // 完整校验查出照片坏了，原文件还在就当场重新复制（#87 ④）：备份车道只有这一个执行者，不会与正在生成的备份抢着写
        let repaired = std::cell::Cell::new(0usize);
        let repair = |entry: &TreeEntry| {
            let fixed = full && repair_object(self.config, &location, entry);
            repaired.set(repaired.get() + usize::from(fixed));
            fixed
        };
        let problems = if !directory.is_dir() {
            vec![format!("备份点目录 {} 已不在", directory.display())]
        } else {
            match load_verify_keys(&key_location(self.config)) {
                Ok(keys) => verify_snapshot(&directory, &location, &keys, full, &repair),
                Err(error) => vec![format!("{error:#}")],
            }
        };
        let what = if full {
            "完整校验（照片逐个重算校验和、导出文件逐个数行数）"
        } else {
            "校验"
        };
        let mut detail = if problems.is_empty() {
            format!("{what}通过")
        } else {
            format!("{what}不通过：{}", problems.join("；"))
        };
        if repaired.get() > 0 {
            detail += &format!("；备份盘上缺的或坏的照片等文件 {} 个已从主系统重新复制，请留意备份盘是不是要坏", repaired.get());
        }
        ops.execute(
            "UPDATE backup_runs SET verify_state=?, verified_at=?, verify_detail=? WHERE id=?",
            params![
                if problems.is_empty() {
                    VERIFY_PASSED
                } else {
                    VERIFY_FAILED
                },
                now_text(),
                detail,
                backup_id
            ],
        )?;
        Ok(problems)
    }

    /// 让备份清单与备份目录一致（PostgreSQL 版）：目录里有、清单里没有的备份点，**签名通过且是 PostgreSQL 版**才补进清单
    /// （#25 问题②：缺签名、签名不对的不登记为可恢复）；清单里有、目录已不在的标「目录已不在」，回来了再标回成功；
    /// 目录在、但签名是停用的旧算法或密钥不认得的标「不能恢复」并写明原因（#66 ③：不等人点了恢复才报不行）。
    pub fn sync_catalog(&self, location: Option<&Path>) -> anyhow::Result<usize> {
        self.sync_catalog_noting(location, &mut RefusedSnapshots::new())
    }

    /// 同 [`Self::sync_catalog`]，常驻的备份进程用：`refused` 跨轮记着「哪个备份点、因为什么不登记」，
    /// 同一个原因只在头一次打日志，原因变了才再打一次。
    pub fn sync_catalog_noting(&self, location: Option<&Path>, refused: &mut RefusedSnapshots) -> anyhow::Result<usize> {
        let config = self.config;
        let ops = open_ops(config)?;
        let location = match location {
            Some(dir) => dir.to_path_buf(),
            None => load_settings(&ops, config)?.backup_dir,
        };
        let keys = load_verify_keys(&key_location(config));
        let mut added = 0;
        let known = std::mem::take(refused);
        if let Ok(entries) = std::fs::read_dir(location.join(SNAPSHOTS_DIR)) {
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();
            for name in names {
                let directory = location.join(SNAPSHOTS_DIR).join(&name);
                if name.ends_with(PARTIAL_SUFFIX) || !directory.join(MANIFEST_FILE).is_file() {
                    continue;
                }
                let listed: bool = ops.query_row(
                    "SELECT EXISTS(SELECT 1 FROM backup_runs WHERE id=?)",
                    [&name],
                    |r| r.get(0),
                )?;
                if listed {
                    continue;
                }
                let problem = match &keys {
                    Err(error) => Some(format!("验不了签：{error:#}")),
                    Ok(keys) => signature_problem(&directory, keys),
                };
                let manifest = read_manifest(&directory);
                let problem = problem.or_else(|| match &manifest {
                    Ok(manifest) => manifest_info(manifest).err().map(|e| format!("{e:#}")),
                    Err(error) => Some(format!("备份说明读不出：{error}")),
                });
                if let Some(problem) = problem {
                    if known.get(&name) != Some(&problem) {
                        tracing::warn!("[备份] 备份目录里的 {name} 不登记为可恢复：{problem}");
                    }
                    refused.insert(name, problem);
                    continue;
                }
                let manifest = manifest?;
                ops.execute(
                    // 看清单的命令行不拿互斥锁，可能与备份进程同时补登同一个：先到的算数
                    "INSERT OR IGNORE INTO backup_runs(id, trigger, requested_by, started_at, finished_at, started_epoch, state, location, total_bytes, file_count, verify_state, detail) \
                     VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        name,
                        manifest["trigger"].as_str().unwrap_or(TRIGGER_MANUAL),
                        manifest["requested_by"].as_str(),
                        manifest["started_at"].as_str().unwrap_or_default(),
                        manifest["finished_at"].as_str(),
                        manifest["started_epoch"].as_f64().unwrap_or(0.0),
                        RUN_OK,
                        location.display().to_string(),
                        manifest["total_bytes"].as_i64(),
                        manifest["file_count"].as_i64(),
                        VERIFY_UNCHECKED,
                        "在备份目录中发现（不是本机生成的清单记录，签名已核对）"
                    ],
                )?;
                added += 1;
            }
        }
        let runs: Vec<(String, String, String)> = {
            let mut statement = ops.prepare(
                "SELECT id, COALESCE(location,''), state FROM backup_runs WHERE state IN (?,?,?)",
            )?;
            let rows = statement.query_map(params![RUN_OK, RUN_MISSING, RUN_UNUSABLE], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, run_location, state) in runs {
            let directory = snapshot_dir(Path::new(&run_location), &id);
            let (now_state, detail) = if !directory.is_dir() {
                (RUN_MISSING, None)
            } else {
                // 公钥读不出时说不准能不能恢复，先不改状态（点恢复时照样验签）
                let Ok(keys) = &keys else { continue };
                match signature_header(&directory, keys) {
                    Err(problem) => (RUN_UNUSABLE, Some(problem)),
                    Ok(_) => (RUN_OK, None),
                }
            };
            if state == now_state {
                continue;
            }
            if let Some(problem) = &detail {
                tracing::warn!("[备份] {id} 不能恢复了：{problem}");
            }
            // 「不能恢复」的原因写进说明，恢复成功状态时一并清掉
            let clear = state == RUN_UNUSABLE;
            ops.execute(
                "UPDATE backup_runs SET state=?1, detail=CASE WHEN ?2 IS NOT NULL THEN ?2 WHEN ?3 THEN NULL ELSE detail END WHERE id=?4",
                params![now_state, detail, clear, id],
            )?;
        }
        Ok(added)
    }

    /// 执行最早的一个排队请求，返回是否执行了（PostgreSQL 版）。由备份进程调用。
    pub fn run_pending_request(&self) -> anyhow::Result<bool> {
        let ops = open_ops(self.config)?;
        let request: Option<(i64, String, Option<String>, String)> = ops
            .query_row(
                "SELECT id, action, backup_id, requested_by FROM backup_requests WHERE state=? ORDER BY id LIMIT 1",
                [REQUEST_PENDING],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((request_id, action, backup_id, actor)) = request else {
            return Ok(false);
        };
        ops.execute(
            "UPDATE backup_requests SET state=?, started_at=? WHERE id=?",
            params![REQUEST_RUNNING, now_text(), request_id],
        )?;
        drop(ops);
        let outcome: anyhow::Result<(bool, String)> = (|| match action.as_str() {
            ACTION_BACKUP => {
                let outcome = self.create_backup(TRIGGER_MANUAL, &actor, true, &[])?;
                Ok((outcome.ok, outcome.summary))
            }
            ACTION_VERIFY => {
                let problems =
                    self.verify_backup(backup_id.as_deref().unwrap_or_default(), true)?;
                Ok((
                    problems.is_empty(),
                    if problems.is_empty() {
                        "完整校验通过".into()
                    } else {
                        format!("完整校验不通过：{}", problems.join("；"))
                    },
                ))
            }
            ACTION_REPLAY => Ok((
                true,
                self.replay_since(backup_id.as_deref().unwrap_or_default(), &actor)?,
            )),
            _ => {
                let outcome = crate::restore::pg::restore_backup(
                    self,
                    backup_id.as_deref().unwrap_or_default(),
                    &actor,
                    Some(request_id),
                )?;
                Ok((outcome.ok, outcome.summary))
            }
        })();
        let (ok, detail) = outcome.unwrap_or_else(|error| (false, format!("{error:#}")));
        finish_request(self.config, request_id, ok, &detail)?;
        Ok(true)
    }

    /// 从某一时刻起重放归档包（#87 ②）：数据库单独按时间点恢复之后，把那一刻之后导入过的包重新导一遍，库里已有的记录按编号去重。
    /// 只登记任务、由常驻后台照常导入，不停网页；结果看「摆渡导入」页。since 是厂区时间（YYYY-MM-DD HH:MM）。返回说明。
    pub fn replay_since(&self, since: &str, actor: &str) -> anyhow::Result<String> {
        let moment = ei_core::calendar::parse_moment(&since.trim().replace(' ', "T"))
            .with_context(|| format!("看不懂时刻「{since}」，请写成 2026-12-27 08:00"))?;
        let location = load_settings(&open_ops(self.config)?, self.config)?.backup_dir;
        let pulled = crate::restore::pull_archive_mirror(self.config, &location)?;
        let packages = self
            .side
            .enqueue_replay(moment.timestamp() as f64, actor)?;
        let mut text = format!("{since} 起归档的包 {packages} 个已排队重放，后台会依次导入，已有的记录不会重复入账；进度和结果看「摆渡导入」页");
        if pulled > 0 {
            text += &format!("。其中本机归档里没有、从备份目录取回 {pulled} 个");
        }
        if let Some(earliest) = crate::restore::archive_coverage(self.config)
            && earliest > moment.timestamp() as f64
        {
            let earliest = chrono::DateTime::from_timestamp(earliest as i64, 0).map(|t| moment_text(&ei_core::calendar::to_factory(&t))).unwrap_or_default();
            text += &format!("。注意：归档最早的一包是 {}，更早的已过保留期，补不回来", earliest.chars().take(16).collect::<String>().replace('T', " "));
        }
        Ok(text)
    }

    /// 有没有停在「执行中」的备份、请求、恢复。调用方须已拿到独占（`exclusive.rs`）：这时没有别处在做，还停着的就都是中断留下的。
    fn has_interrupted(&self) -> anyhow::Result<bool> {
        Ok(open_ops(self.config)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM backup_runs WHERE state=?1) OR EXISTS(SELECT 1 FROM backup_requests WHERE state=?2) \
             OR EXISTS(SELECT 1 FROM restore_log WHERE state='running')",
            [RUN_RUNNING, REQUEST_RUNNING],
            |r| r.get(0),
        )?)
    }

    /// 拿到独占之后、动手之前调：别的进程（如被掐断的恢复命令）留下的「执行中」先处置掉。没有就什么都不做。
    pub fn settle_interrupted(&self) -> anyhow::Result<()> {
        if self.has_interrupted()? { self.recover_interrupted() } else { Ok(()) }
    }

    /// 备份进程启动时调用（PostgreSQL 版，#25 问题①），须已拿到独占：上次进程中断时停在「执行中」的请求与备份记为失败、清掉半截目录；
    /// 停在执行中的恢复按「库写回了没有」分开处置——没写回的记失败（库没动），写回了的记「需人工处置」、维护标记保留。
    /// 维护标记只在没有待人工处置的恢复时才撤。
    pub fn recover_interrupted(&self) -> anyhow::Result<()> {
        let config = self.config;
        let ops = open_ops(config)?;
        let running: Vec<(String, String)> = {
            let mut statement =
                ops.prepare("SELECT id, COALESCE(location,'') FROM backup_runs WHERE state=?")?;
            let rows = statement.query_map([RUN_RUNNING], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, location) in running {
            let _ = remove_path(
                &Path::new(&location)
                    .join(SNAPSHOTS_DIR)
                    .join(format!("{id}{PARTIAL_SUFFIX}")),
            );
            ops.execute(
                "UPDATE backup_runs SET state=?, finished_at=?, detail='备份进程中断，备份未完成' WHERE id=?",
                params![RUN_FAILED, now_text(), id],
            )?;
        }
        ops.execute(
            "UPDATE backup_requests SET state=?, finished_at=?, result='备份进程中断，未执行完；如需要请重新提交' WHERE state=?",
            params![REQUEST_FAILED, now_text(), REQUEST_RUNNING],
        )?;
        ops.execute(
            "UPDATE restore_log SET state='failed', finished_at=?, detail=COALESCE(detail,'')||? WHERE state='running' AND db_written=0",
            params![now_text(), "；备份进程在写回主库之前中断，主库没有改动，可重新恢复"],
        )?;
        ops.execute(
            "UPDATE restore_log SET state=?, finished_at=?, detail=COALESCE(detail,'')||? WHERE state='running' AND db_written=1",
            params![
                RESTORE_ATTENTION,
                now_text(),
                "；备份进程在主库写回之后中断，照片对齐、摆渡包重放、下发采集端配置可能没做完，需人工处置：可重新恢复到同一备份点，或从「恢复前自动备份」恢复回去；处置完在备份页解除维护"
            ],
        )?;
        crate::restore::pg::sync_maintenance_flag(config, &ops)?;
        Ok(())
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    /// 一台机器的密钥位置（不读环境变量，测试之间互不影响）。
    fn machine(dir: &Path, public_file: Option<PathBuf>) -> KeyLocation {
        KeyLocation {
            path: dir.join(DEFAULT_KEY_FILE),
            public_file,
        }
    }

    /// 造一个只有备份说明的备份点目录。
    fn snapshot(dir: &Path) -> PathBuf {
        let directory = dir.join("snapshot");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(MANIFEST_FILE), b"{\"backup_id\":\"x\"}").unwrap();
        directory
    }

    #[test]
    fn 签名与_rfc8032_测试向量一致() {
        // RFC 8032 第 7.1 节 TEST 2（一个字节的消息 0x72）
        let dir = tempfile::tempdir().unwrap();
        let location = machine(dir.path(), None);
        std::fs::write(
            &location.path,
            format!("{PRIVATE_KEY_PREFIX}4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb"),
        )
        .unwrap();
        let key = load_signing_key(&location).unwrap();
        assert_eq!(
            hex::encode(key.public().0),
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
        );
        assert_eq!(
            hex::encode(key.0.sign(&[0x72])),
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
        );
    }

    #[test]
    fn 换机只带公钥能验旧备份_私钥留在原机() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        let old_location = machine(&old, None);
        let directory = snapshot(dir.path());
        sign_manifest(&directory, &load_or_create_key(&old_location).unwrap()).unwrap();

        // 新机什么都没带：说清楚缺什么
        let error = load_verify_keys(&machine(&new, None)).unwrap_err();
        assert!(error.to_string().contains("MAIN_BACKUP_PUBLIC_KEY_FILE"));
        // 只带公钥清单（允许说明行）：能验；验签不会顺手生成私钥
        let list = dir.path().join("trusted.txt");
        let public = std::fs::read_to_string(public_key_path(&old_location.path)).unwrap();
        std::fs::write(&list, format!("# 原主系统\n\n{public}")).unwrap();
        let location = machine(&new, Some(list.clone()));
        assert_eq!(
            signature_problem(&directory, &load_verify_keys(&location).unwrap()),
            None
        );
        assert!(!location.path.exists());
        // 新机有了自己的私钥之后，旧备份仍认；只认自己那把时不认
        let own = load_or_create_key(&location).unwrap();
        assert_eq!(load_verify_keys(&location).unwrap().len(), 2);
        assert_eq!(
            signature_problem(&directory, &load_verify_keys(&location).unwrap()),
            None
        );
        assert!(
            signature_problem(&directory, &[own.public()])
                .unwrap()
                .contains("不在本机认可的公钥里")
        );

        // 清单里有坏行、或清单读不出：报错，不悄悄少认
        std::fs::write(&list, format!("{public}乱写的一行\n")).unwrap();
        assert!(
            load_verify_keys(&location)
                .unwrap_err()
                .to_string()
                .contains("第 2 行")
        );
        std::fs::remove_file(&list).unwrap();
        assert!(load_verify_keys(&location).is_err());
    }

    #[test]
    fn 改动_冒充编号_换成弱算法都不认() {
        let dir = tempfile::tempdir().unwrap();
        let directory = snapshot(dir.path());
        let key = load_or_create_key(&machine(&dir.path().join("a"), None)).unwrap();
        let trusted = [key.public()];
        let forger = load_or_create_key(&machine(&dir.path().join("b"), None)).unwrap();
        // 别的私钥签的，把编号改成受信的那把
        sign_manifest(&directory, &forger).unwrap();
        let file = directory.join(SIGNATURE_FILE);
        let forged = std::fs::read_to_string(&file)
            .unwrap()
            .replace(&forger.public().id(), &key.public().id());
        std::fs::write(&file, forged).unwrap();
        assert!(
            signature_problem(&directory, &trusted)
                .unwrap()
                .contains("被改动过")
        );
        // 真签名，但说明被改过
        sign_manifest(&directory, &key).unwrap();
        assert_eq!(signature_problem(&directory, &trusted), None);
        std::fs::write(directory.join(MANIFEST_FILE), b"{\"backup_id\":\"y\"}").unwrap();
        assert!(
            signature_problem(&directory, &trusted)
                .unwrap()
                .contains("被改动过")
        );
        // 把算法标记换成 HMAC、拿公开的公钥当密钥算签名：不认识的算法整个不认，降不了级
        let manifest = std::fs::read(directory.join(MANIFEST_FILE)).unwrap();
        let mac = crate::api_tokens::hmac_sha256_hex(&trusted[0].0, &manifest);
        std::fs::write(
            &file,
            format!("hmac-sha256\n{}\n{mac}\n", trusted[0].id()),
        )
        .unwrap();
        assert!(
            signature_problem(&directory, &trusted)
                .unwrap()
                .contains("hmac-sha256 不认识")
        );
    }

    #[test]
    fn 裸十六进制密钥与公钥都不能当私钥用_报错不带密钥内容() {
        let dir = tempfile::tempdir().unwrap();
        let location = machine(dir.path(), None);
        let secret = "ab".repeat(KEY_BYTES);
        for text in [
            secret.clone(),
            format!("{PUBLIC_KEY_PREFIX}{secret}"),
            format!("{PRIVATE_KEY_PREFIX}{}", &secret[2..]),
        ] {
            std::fs::write(&location.path, &text).unwrap();
            let error = format!("{:#}", load_or_create_key(&location).err().unwrap());
            assert!(error.contains("不是 Ed25519 备份签名私钥"), "{error}");
            assert!(!error.contains("abab"), "错误信息不许带密钥内容");
            assert_eq!(
                std::fs::read_to_string(&location.path).unwrap(),
                text,
                "不覆盖已有文件"
            );
        }
    }
}
