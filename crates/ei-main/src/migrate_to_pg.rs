//! 从 SQLite 旧库一次性搬数据到 PostgreSQL（工单 #45）：搬数、校验、断点续搬，以及回切对账（见 [`rollback`]）。
//!
//! 在双端架构里的位置：主系统一次切换（2026-12-13 项目方定版「一次切换」）的中间一步。切换步骤见
//! docs/cutover-postgres.md：停旧版 → 旧版做最后一次备份 → `main pg migrate` 建空库 → 本命令搬数并校验 →
//! 起 PostgreSQL 版 → 冒烟 → 开门。采集端仍用 SQLite，不在本命令范围。
//!
//! 做法：
//!   - **计划从 PostgreSQL 目录表现推**：public 与 fingerprints 两个 schema 的全部表（schema_migrations、data_moves 除外），
//!     public ↔ main.db、fingerprints ↔ fingerprints.db（照片指纹并进同一个库，见 pg/schema_v1.sql）。列名两边一致才搬：
//!     旧库有、新库没有的表或列一律报错（不悄悄丢数据）；新库独有的列必须可空或有默认值（如任务队列的租约列）；
//!     新库独有的表必须是空的。按外键分层，同层各表并发搬（默认 4 路，每路自己的 PostgreSQL 连接与 SQLite 只读连接），
//!     搬一张表是一个事务、用二进制 COPY 一次灌进去，主键原样照抄，搬完把自增编号推到最大值之后。
//!   - **类型**：新库只有 BIGINT、DOUBLE PRECISION、TEXT 三种列；旧库的时刻本来就是应用写的文本（厂区时区 RFC3339），
//!     原样照抄、不改格式，新旧版本按同一格式比较先后。类型对不上（例如整数列里存了文本）报错并指出表、列与第几行。
//!   - **留痕表护栏不用停**：只追加留痕表的触发器只拦改、删、清空，迁移账号是表主人，照常可以插入；
//!     所以不需要工单里写的「临时停护栏」，护栏全程开着。
//!   - **任务队列**：旧库里停在「执行中」的任务没有租约（新库第 2 版才有的列），新版只回收租约过期的执行中任务，
//!     照抄会永远卡住；搬的时候给这些行记上已过期的租约（领取者记 migrate-to-pg），新版起来后第一轮就回收重排。
//!   - **校验**：逐表两边同时按主键顺序读（文本主键按字节序：SQLite 用 BINARY、PostgreSQL 用 COLLATE "C"），
//!     每 1 万行算一段 SHA-256（值按类型规范编码），比行数与每段摘要；对不上报出第一段对不上的主键范围。
//!     PostgreSQL 一侧在只读的可重复读事务里读，读的是同一个快照。
//!   - **断点续搬**：开搬即在 data_moves 登记一行；中途失败再跑同一命令，已有行的表先校验——一致就跳过，不一致报错；
//!     空表接着搬。登记行校验通过前主系统拒绝启动（pg::migrate::check_no_unfinished_move）。
//!   - **防并发与防改源**：会话级咨询锁防两个搬数命令同时跑；开搬前后各记一次旧库文件（含 -wal）的大小与修改时间，
//!     变了就不认这次校验（旧版没停干净）；数据目录里有「恢复中」标记拒绝开搬。
//!   - **补充上报开关按事业部（#35）**：旧库是全厂一个开关（collector_switches 一行），照抄进新库的同名老表；
//!     校验通过后在记「已校验」的同一事务里按当前值拆给各已有事业部（新表 collector_division_switches），记一条留痕。
//!   - `--dry-run`：只读旧库、逐行按新库列类型转换一遍、报行数与问题，不往新库写任何东西。

pub mod rollback;
#[cfg(test)]
mod tests;

use anyhow::{Context, bail, ensure};
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::{ToSql, Type};
use postgres::{Client, IsolationLevel, NoTls};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use crate::pg::{self, PgConfig};

/// 本工具认的旧主库表结构版本：旧版最后一版（schema::main_migrations 的最后一版，测试里核对）。
/// 旧库版本不是这个就拒绝搬：低了说明旧版没升到最后一版，高了说明旧版又加了表、本工具没跟上。
pub const EXPECTED_SQLITE_MAIN_VERSION: i64 = 13;
/// 本工具认的旧指纹库表结构版本。
pub const EXPECTED_SQLITE_FINGERPRINT_VERSION: i64 = 1;
/// 校验分段：每段行数。
pub const CHUNK_ROWS: usize = 10_000;
/// 防两个搬数命令同时跑的会话级咨询锁编号（"#45" 的字节）。
const ADVISORY_KEY: i64 = 0x2334_35;
/// 搬数时给旧库「执行中」任务记的领取者（新版第一轮回收时认得出来）。
pub const MIGRATION_CLAIMER: &str = "migrate-to-pg";
/// 搬数时给旧库「执行中」任务记的租约到期时刻（早于任何时刻 = 已过期）。
pub const EXPIRED_LEASE: &str = "1970-01-01T00:00:00.000Z";
/// 默认并发路数。
pub const DEFAULT_WORKERS: usize = 4;

/// 旧库的两个文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Source {
    /// main.db
    Main,
    /// fingerprints.db
    Fingerprints,
}

impl Source {
    pub fn file_name(self) -> &'static str {
        match self {
            Source::Main => "main.db",
            Source::Fingerprints => "fingerprints.db",
        }
    }
    fn pg_schema(self) -> &'static str {
        match self {
            Source::Main => "public",
            Source::Fingerprints => "fingerprints",
        }
    }
    fn expected_version(self) -> i64 {
        match self {
            Source::Main => EXPECTED_SQLITE_MAIN_VERSION,
            Source::Fingerprints => EXPECTED_SQLITE_FINGERPRINT_VERSION,
        }
    }
}

/// 新库列类型（只有这三种，见 pg/schema_v1.sql 文件头）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Int,
    Float,
    Text,
}

impl Kind {
    fn from_pg(data_type: &str) -> anyhow::Result<Kind> {
        Ok(match data_type {
            "bigint" => Kind::Int,
            "double precision" => Kind::Float,
            "text" => Kind::Text,
            other => bail!("新库出现了本工具不认识的列类型 {other}（只认 bigint、double precision、text）"),
        })
    }
    fn pg_type(self) -> Type {
        match self {
            Kind::Int => Type::INT8,
            Kind::Float => Type::FLOAT8,
            Kind::Text => Type::TEXT,
        }
    }
}

/// 一列。
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
}

/// 一张表的搬法。
#[derive(Debug, Clone)]
pub struct TablePlan {
    pub source: Source,
    /// 表名（两边一样，不带 schema）
    pub name: String,
    /// 要搬的列（两边都有的列，按新库列顺序）
    pub columns: Vec<Column>,
    /// 主键列（按主键里的顺序）
    pub primary_key: Vec<String>,
    /// 自增（identity）列
    pub identity: Vec<String>,
    /// 外键指向的表（限定名）
    pub parents: BTreeSet<String>,
}

impl TablePlan {
    /// 新库里的限定名（public 表不带前缀，与 regclass 的写法一致）。
    pub fn qualified(&self) -> String {
        qualified(self.source.pg_schema(), &self.name)
    }
    fn column_list(&self) -> String {
        self.columns.iter().map(|c| quote(&c.name)).collect::<Vec<_>>().join(", ")
    }
}

fn qualified(schema: &str, name: &str) -> String {
    if schema == "public" { name.to_string() } else { format!("{schema}.{name}") }
}

/// 加双引号的标识符（列名里万一有关键字）。
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 整个搬法：按外键分好层。
#[derive(Debug, Clone)]
pub struct Plan {
    /// 每层的表（同层之间没有外键依赖，可以并发搬）
    pub levels: Vec<Vec<TablePlan>>,
    /// 新库独有、旧库没有的表（必须是空的）
    pub pg_only: Vec<String>,
}

impl Plan {
    pub fn tables(&self) -> impl Iterator<Item = &TablePlan> {
        self.levels.iter().flatten()
    }
}

/// 命令参数。
#[derive(Debug, Clone)]
pub struct Options {
    /// 旧库所在的数据目录（main.db、fingerprints.db 所在处），默认取 MAIN_DATA
    pub sqlite_dir: PathBuf,
    /// 并发路数
    pub workers: usize,
    /// 只读演练：不写新库
    pub dry_run: bool,
}

/// 逐表结果。
#[derive(Debug, Clone, Serialize, Default)]
pub struct TableReport {
    pub table: String,
    pub source_rows: u64,
    pub target_rows: u64,
    /// copied 本次搬进去 / skipped 上次已搬且一致 / dry-run 只读演练 / empty 两边都空
    pub action: String,
    pub copy_ms: u128,
    pub verify_ms: u128,
    /// 全表摘要（各段摘要再取 SHA-256，前 16 位十六进制）；只读演练不算
    pub digest: String,
    /// 只读演练里旧库「执行中」任务数（任务队列才有）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_tasks_fixed: Option<u64>,
}

/// 整体结果。
#[derive(Debug, Clone, Serialize, Default)]
pub struct MoveReport {
    pub move_id: Option<i64>,
    pub source_dir: String,
    pub dry_run: bool,
    pub tables: Vec<TableReport>,
    pub total_rows: u64,
    pub copy_seconds: f64,
    pub verify_seconds: f64,
    /// 搬完后收集统计信息（ANALYZE）的耗时（#47：刚 COPY 进来的表没有统计信息，查询计划会走错，导入一条要一两秒，直到自动清理进程来补）
    pub analyze_seconds: f64,
    pub verified_at: Option<String>,
}

impl MoveReport {
    /// 给人看的摘要（命令行打印）。
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for table in &self.tables {
            out.push_str(&format!(
                "  {:<34} 旧库 {:>9} 行  新库 {:>9} 行  {:<8} 搬 {:>6} ms  校验 {:>6} ms  {}\n",
                table.table, table.source_rows, table.target_rows, table.action, table.copy_ms, table.verify_ms, table.digest
            ));
        }
        out.push_str(&format!(
            "共 {} 张表、{} 行；搬数 {:.1} 秒，校验 {:.1} 秒，收集统计信息 {:.1} 秒{}\n",
            self.tables.len(),
            self.total_rows,
            self.copy_seconds,
            self.verify_seconds,
            self.analyze_seconds,
            if self.dry_run { "（只读演练，新库未写入）" } else { "" }
        ));
        out
    }
}

// ---------------------------------------------------------------------------------------------
// 命令行
// ---------------------------------------------------------------------------------------------

const USAGE: &str = "用法：equip-inspection main migrate-to-pg [--dry-run] [--workers N] [--sqlite-dir 目录]
       equip-inspection main migrate-to-pg verify [--workers N] [--sqlite-dir 目录]
       equip-inspection main migrate-to-pg rollback-list --out 文件
       equip-inspection main migrate-to-pg rollback-verify --list 文件 [--sqlite-dir 目录]
  需要 MAIN_PG_URL 与 MAIN_PG_MIGRATE_URL（迁移账号）；旧库目录默认取 MAIN_DATA。切换步骤见 docs/cutover-postgres.md";

fn flag_value(args: &[String], flag: &str) -> anyhow::Result<Option<String>> {
    match args.iter().position(|a| a == flag) {
        Some(index) => Ok(Some(args.get(index + 1).with_context(|| format!("{flag} 后面要跟一个值\n{USAGE}"))?.clone())),
        None => Ok(None),
    }
}

/// `main migrate-to-pg ...`
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let known = ["--dry-run", "--workers", "--sqlite-dir", "--out", "--list"];
    let mut rest = args.iter().peekable();
    let sub = match args.first().map(String::as_str) {
        Some(s @ ("verify" | "rollback-list" | "rollback-verify")) => {
            rest.next();
            Some(s)
        }
        _ => None,
    };
    let mut index = 0;
    let tail: Vec<String> = rest.cloned().collect();
    while index < tail.len() {
        let arg = tail[index].as_str();
        ensure!(known.contains(&arg), "不认识的参数 {arg}\n{USAGE}");
        index += if arg == "--dry-run" { 1 } else { 2 };
    }
    let sqlite_dir = flag_value(&tail, "--sqlite-dir")?.map(PathBuf::from).unwrap_or_else(|| ei_core::env_path("MAIN_DATA", "./data/main"));
    let workers = match flag_value(&tail, "--workers")? {
        Some(text) => text.parse::<usize>().ok().filter(|n| (1..=32).contains(n)).with_context(|| format!("--workers 应为 1–32 的整数\n{USAGE}"))?,
        None => DEFAULT_WORKERS,
    };
    let options = Options { sqlite_dir, workers, dry_run: tail.iter().any(|a| a == "--dry-run") };
    match sub {
        Some("rollback-verify") => {
            let list = flag_value(&tail, "--list")?.with_context(|| format!("rollback-verify 要 --list 文件\n{USAGE}"))?;
            let outcome = rollback::verify_list(&options.sqlite_dir, Path::new(&list))?;
            println!("{}", outcome.to_text());
            ensure!(outcome.missing.is_empty(), "回切后旧库里缺 {} 条切换后入账的记录，见上面清单，需人工处理", outcome.missing.len());
            return Ok(());
        }
        _ => {}
    }
    let config = PgConfig::from_env()?;
    let migrator = config.migrator.clone().context("未设置环境变量 MAIN_PG_MIGRATE_URL（迁移账号的 PostgreSQL 连接串），搬数据要用迁移账号")?;
    match sub {
        Some("rollback-list") => {
            let out = flag_value(&tail, "--out")?.with_context(|| format!("rollback-list 要 --out 文件\n{USAGE}"))?;
            let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
            let list = rollback::build_list(&mut client)?;
            list.write(Path::new(&out))?;
            println!("{}", list.to_text(Path::new(&out)));
            Ok(())
        }
        Some("verify") => {
            let report = verify_only(&migrator, &options)?;
            print!("{}", report.to_text());
            println!("校验通过");
            Ok(())
        }
        _ => {
            let report = run(&migrator, &options)?;
            print!("{}", report.to_text());
            if options.dry_run {
                println!("只读演练完成：旧库全部行都能按新库列类型转换");
            } else {
                println!("搬数完成且校验通过（第 {} 次，切换时刻 {}）；可以启动 PostgreSQL 版", report.move_id.unwrap_or_default(), report.verified_at.clone().unwrap_or_default());
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 旧库
// ---------------------------------------------------------------------------------------------

/// 只读打开旧库文件（不建文件、不迁移、不改日志模式）。
pub fn open_source(dir: &Path, source: Source) -> anyhow::Result<Connection> {
    let path = dir.join(source.file_name());
    ensure!(path.is_file(), "旧库文件不存在：{}", path.display());
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("只读打开旧库 {}", path.display()))?;
    connection.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(connection)
}

/// 旧库文件的「指纹」：库文件与 -wal 的大小与修改时间。搬数前后各记一次，变了说明有人在写旧库。
pub fn source_stamp(dir: &Path) -> BTreeMap<String, Option<(u64, SystemTime)>> {
    let mut stamp = BTreeMap::new();
    for source in [Source::Main, Source::Fingerprints] {
        for suffix in ["", "-wal"] {
            let name = format!("{}{suffix}", source.file_name());
            let meta = std::fs::metadata(dir.join(&name)).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
            stamp.insert(name, meta);
        }
    }
    stamp
}

fn check_source(dir: &Path) -> anyhow::Result<()> {
    ensure!(
        !dir.join(crate::restore::MAINTENANCE_FLAG_FILE).exists(),
        "旧数据目录里有「恢复中」标记（{}），旧版还在恢复数据，不能搬",
        crate::restore::MAINTENANCE_FLAG_FILE
    );
    for source in [Source::Main, Source::Fingerprints] {
        let connection = open_source(dir, source)?;
        let version: i64 = connection
            .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |r| r.get(0))
            .with_context(|| format!("读 {} 的表结构版本", source.file_name()))?;
        ensure!(
            version == source.expected_version(),
            "{} 的表结构是第 {version} 版，本工具只认第 {} 版：请先用旧版最后一个发布版启动一次让旧库升到最新再搬",
            source.file_name(),
            source.expected_version()
        );
    }
    Ok(())
}

fn sqlite_tables(connection: &Connection) -> anyhow::Result<BTreeSet<String>> {
    let mut statement = connection.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name <> 'schema_migrations'")?;
    let names = statement.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
    Ok(names)
}

fn sqlite_columns(connection: &Connection, table: &str) -> anyhow::Result<Vec<String>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
    let names = statement.query_map([], |r| r.get::<_, String>(1))?.collect::<Result<_, _>>()?;
    Ok(names)
}

// ---------------------------------------------------------------------------------------------
// 计划
// ---------------------------------------------------------------------------------------------

/// 从新库目录表与旧库表清单推出搬法。新旧对不上的地方直接报错。
pub fn build_plan(client: &mut Client, sqlite_dir: &Path) -> anyhow::Result<Plan> {
    let mut tables: Vec<TablePlan> = Vec::new();
    let mut pg_only = Vec::new();
    for source in [Source::Main, Source::Fingerprints] {
        let sqlite = open_source(sqlite_dir, source)?;
        let mut sqlite_names = sqlite_tables(&sqlite)?;
        let schema = source.pg_schema();
        let pg_names: Vec<String> = client
            .query(
                "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace \
                 WHERE c.relkind='r' AND n.nspname=$1 AND c.relname NOT IN ('schema_migrations','data_moves') ORDER BY 1",
                &[&schema],
            )?
            .iter()
            .map(|r| r.get(0))
            .collect();
        for name in pg_names {
            let full = qualified(schema, &name);
            if !sqlite_names.remove(&name) {
                pg_only.push(full);
                continue;
            }
            let source_columns: BTreeSet<String> = sqlite_columns(&sqlite, &name)?.into_iter().collect();
            let mut columns = Vec::new();
            let mut identity = Vec::new();
            for row in client.query(
                "SELECT column_name::text, data_type::text, is_nullable::text, column_default IS NOT NULL OR is_identity='YES', is_identity='YES' \
                 FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2 ORDER BY ordinal_position",
                &[&schema, &name],
            )? {
                let (column, data_type, nullable, has_default, is_identity): (String, String, String, bool, bool) =
                    (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
                let kind = Kind::from_pg(&data_type).with_context(|| format!("{full}.{column}"))?;
                if is_identity {
                    identity.push(column.clone());
                }
                if source_columns.contains(&column) {
                    columns.push(Column { name: column, kind });
                } else {
                    ensure!(
                        nullable == "YES" || has_default,
                        "{full}.{column} 是新库独有的列，既不可空也没有默认值，旧数据搬不进去：本工具需要跟着表结构改"
                    );
                }
            }
            let target_names: BTreeSet<&str> = columns.iter().map(|c| c.name.as_str()).collect();
            let lost: Vec<&String> = source_columns.iter().filter(|c| !target_names.contains(c.as_str())).collect();
            ensure!(lost.is_empty(), "{full} 在旧库里有新库没有的列 {lost:?}：直接搬会丢数据，本工具需要跟着表结构改");
            let regclass = full.clone();
            let primary_key: Vec<String> = client
                .query(
                    "SELECT a.attname::text FROM pg_index i JOIN pg_attribute a ON a.attrelid=i.indrelid AND a.attnum = ANY(i.indkey) \
                     WHERE i.indrelid=$1::text::regclass AND i.indisprimary ORDER BY array_position(i.indkey::int2[], a.attnum)",
                    &[&regclass],
                )?
                .iter()
                .map(|r| r.get(0))
                .collect();
            ensure!(!primary_key.is_empty(), "{full} 没有主键，没法按主键分段校验");
            for key in &primary_key {
                ensure!(target_names.contains(key.as_str()), "{full} 的主键列 {key} 旧库里没有");
            }
            let parents: BTreeSet<String> = client
                .query("SELECT confrelid::regclass::text FROM pg_constraint WHERE conrelid=$1::text::regclass AND contype='f'", &[&regclass])?
                .iter()
                .map(|r| r.get::<_, String>(0))
                .filter(|parent| *parent != full)
                .collect();
            tables.push(TablePlan { source, name, columns, primary_key, identity, parents });
        }
        ensure!(
            sqlite_names.is_empty(),
            "{} 里有新库没有的表 {:?}：直接搬会丢数据，本工具需要跟着表结构改",
            source.file_name(),
            sqlite_names
        );
    }
    Ok(Plan { levels: levels(tables)?, pg_only })
}

/// 按外键分层：每层的表只依赖更早层的表。
fn levels(mut remaining: Vec<TablePlan>) -> anyhow::Result<Vec<Vec<TablePlan>>> {
    let all: BTreeSet<String> = remaining.iter().map(TablePlan::qualified).collect();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut levels = Vec::new();
    while !remaining.is_empty() {
        let (ready, waiting): (Vec<_>, Vec<_>) =
            remaining.into_iter().partition(|t| t.parents.iter().all(|p| done.contains(p) || !all.contains(p)));
        ensure!(!ready.is_empty(), "外键有环，排不出搬的先后：{:?}", waiting.iter().map(TablePlan::qualified).collect::<Vec<_>>());
        done.extend(ready.iter().map(TablePlan::qualified));
        levels.push(ready);
        remaining = waiting;
    }
    Ok(levels)
}

// ---------------------------------------------------------------------------------------------
// 值的转换与规范编码
// ---------------------------------------------------------------------------------------------

/// 一个值（按新库列类型转换后）。
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}

static NULL_INT: Option<i64> = None;
static NULL_FLOAT: Option<f64> = None;
static NULL_TEXT: Option<String> = None;

impl Cell {
    /// 旧库的值按新库列类型转换。转不了就报错（不猜）。
    fn from_sqlite(value: ValueRef<'_>, kind: Kind) -> Result<Cell, String> {
        Ok(match (kind, value) {
            (_, ValueRef::Null) => Cell::Null,
            (Kind::Int, ValueRef::Integer(v)) => Cell::Int(v),
            (Kind::Float, ValueRef::Real(v)) => Cell::Float(v),
            (Kind::Float, ValueRef::Integer(v)) => Cell::Float(v as f64),
            (Kind::Text, ValueRef::Text(bytes)) => Cell::Text(String::from_utf8(bytes.to_vec()).map_err(|_| "文本不是有效的 UTF-8".to_string())?),
            (Kind::Text, ValueRef::Integer(v)) => Cell::Text(v.to_string()),
            (kind, value) => return Err(format!("新库列类型 {kind:?} 放不下旧库的值 {value:?}")),
        })
    }

    fn as_sql(&self, kind: Kind) -> &(dyn ToSql + Sync) {
        match (self, kind) {
            (Cell::Null, Kind::Int) => &NULL_INT,
            (Cell::Null, Kind::Float) => &NULL_FLOAT,
            (Cell::Null, Kind::Text) => &NULL_TEXT,
            (Cell::Int(v), _) => v,
            (Cell::Float(v), _) => v,
            (Cell::Text(v), _) => v,
        }
    }

    /// 规范编码进摘要：类型标记 + 值（整数 8 字节小端、实数按位 8 字节小端、文本 8 字节长度 + 字节）。
    fn feed(&self, hasher: &mut Sha256) {
        match self {
            Cell::Null => hasher.update([0u8]),
            Cell::Int(v) => {
                hasher.update([1u8]);
                hasher.update(v.to_le_bytes());
            }
            Cell::Float(v) => {
                hasher.update([2u8]);
                hasher.update(v.to_bits().to_le_bytes());
            }
            Cell::Text(v) => {
                hasher.update([3u8]);
                hasher.update((v.len() as u64).to_le_bytes());
                hasher.update(v.as_bytes());
            }
        }
    }

    fn show(&self) -> String {
        match self {
            Cell::Null => "空".into(),
            Cell::Int(v) => v.to_string(),
            Cell::Float(v) => v.to_string(),
            Cell::Text(v) => v.clone(),
        }
    }
}

fn read_sqlite_row(row: &rusqlite::Row<'_>, plan: &TablePlan, row_no: u64) -> anyhow::Result<Vec<Cell>> {
    plan.columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            Cell::from_sqlite(row.get_ref(i)?, column.kind).map_err(|why| anyhow::anyhow!("{}.{} 第 {row_no} 行：{why}", plan.qualified(), column.name))
        })
        .collect()
}

fn read_pg_row(row: &postgres::Row, plan: &TablePlan) -> anyhow::Result<Vec<Cell>> {
    plan.columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            Ok(match column.kind {
                Kind::Int => row.try_get::<_, Option<i64>>(i)?.map_or(Cell::Null, Cell::Int),
                Kind::Float => row.try_get::<_, Option<f64>>(i)?.map_or(Cell::Null, Cell::Float),
                Kind::Text => row.try_get::<_, Option<String>>(i)?.map_or(Cell::Null, Cell::Text),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 分段摘要
// ---------------------------------------------------------------------------------------------

/// 一段的摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub rows: u64,
    pub first_key: String,
    pub last_key: String,
    pub hash: [u8; 32],
}

/// 一张表一侧的分段摘要。
#[derive(Debug, Clone, Default)]
pub struct TableDigest {
    pub rows: u64,
    pub chunks: Vec<Chunk>,
}

struct Chunker<'a> {
    plan: &'a TablePlan,
    key_index: Vec<usize>,
    out: TableDigest,
    hasher: Sha256,
    rows: u64,
    first_key: String,
    last_key: String,
}

impl<'a> Chunker<'a> {
    fn new(plan: &'a TablePlan) -> Self {
        let key_index = plan.primary_key.iter().map(|k| plan.columns.iter().position(|c| &c.name == k).expect("主键列在列清单里")).collect();
        Chunker { plan, key_index, out: TableDigest::default(), hasher: Sha256::new(), rows: 0, first_key: String::new(), last_key: String::new() }
    }
    fn key(&self, cells: &[Cell]) -> String {
        self.key_index.iter().map(|&i| cells[i].show()).collect::<Vec<_>>().join("/")
    }
    fn push(&mut self, cells: &[Cell]) {
        debug_assert_eq!(cells.len(), self.plan.columns.len());
        if self.rows == 0 {
            self.first_key = self.key(cells);
        }
        for cell in cells {
            cell.feed(&mut self.hasher);
        }
        self.rows += 1;
        if self.rows as usize == CHUNK_ROWS {
            self.last_key = self.key(cells);
            self.flush();
        } else {
            self.last_key = self.key(cells);
        }
    }
    fn flush(&mut self) {
        if self.rows == 0 {
            return;
        }
        let hasher = std::mem::take(&mut self.hasher);
        self.out.rows += self.rows;
        self.out.chunks.push(Chunk {
            rows: self.rows,
            first_key: std::mem::take(&mut self.first_key),
            last_key: std::mem::take(&mut self.last_key),
            hash: hasher.finalize().into(),
        });
        self.rows = 0;
    }
    fn finish(mut self) -> TableDigest {
        self.flush();
        self.out
    }
}

impl TableDigest {
    /// 全表摘要（前 16 位十六进制，报告用）。
    pub fn short(&self) -> String {
        let mut hasher = Sha256::new();
        for chunk in &self.chunks {
            hasher.update(chunk.hash);
        }
        hex::encode(hasher.finalize())[..16].to_string()
    }
}

fn sqlite_order(plan: &TablePlan) -> String {
    plan.primary_key
        .iter()
        .map(|k| {
            let kind = plan.columns.iter().find(|c| &c.name == k).map(|c| c.kind);
            if kind == Some(Kind::Text) { format!("{} COLLATE BINARY", quote(k)) } else { quote(k) }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn pg_order(plan: &TablePlan) -> String {
    plan.primary_key
        .iter()
        .map(|k| {
            let kind = plan.columns.iter().find(|c| &c.name == k).map(|c| c.kind);
            if kind == Some(Kind::Text) { format!("{} COLLATE \"C\"", quote(k)) } else { quote(k) }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 旧库一侧按主键顺序算分段摘要。
pub fn digest_sqlite(sqlite_dir: &Path, plan: &TablePlan) -> anyhow::Result<TableDigest> {
    let connection = open_source(sqlite_dir, plan.source)?;
    let sql = format!("SELECT {} FROM {} ORDER BY {}", plan.column_list(), quote(&plan.name), sqlite_order(plan));
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut chunker = Chunker::new(plan);
    let mut row_no = 0;
    while let Some(row) = rows.next()? {
        row_no += 1;
        chunker.push(&read_sqlite_row(row, plan, row_no)?);
    }
    Ok(chunker.finish())
}

/// 新库一侧按主键顺序算分段摘要（只读的可重复读事务：读同一个快照）。
pub fn digest_pg(client: &mut Client, plan: &TablePlan) -> anyhow::Result<TableDigest> {
    let mut tx = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
    let sql = format!("SELECT {} FROM {} ORDER BY {}", plan.column_list(), plan.qualified(), pg_order(plan));
    let mut chunker = Chunker::new(plan);
    {
        let mut rows = tx.query_raw(&sql, std::iter::empty::<&(dyn ToSql + Sync)>()).map_err(pg_error)?;
        while let Some(row) = rows.next().map_err(pg_error)? {
            chunker.push(&read_pg_row(&row, plan)?);
        }
    }
    tx.commit()?;
    Ok(chunker.finish())
}

/// 两侧分段摘要比对；对不上返回说明（第一段对不上的主键范围）。
pub fn compare(plan: &TablePlan, source: &TableDigest, target: &TableDigest) -> Result<(), String> {
    for (index, (a, b)) in source.chunks.iter().zip(&target.chunks).enumerate() {
        if a != b {
            return Err(format!(
                "{} 第 {} 段对不上：旧库这段 {} 行（主键 {} 至 {}），新库这段 {} 行（主键 {} 至 {}）",
                plan.qualified(),
                index + 1,
                a.rows,
                a.first_key,
                a.last_key,
                b.rows,
                b.first_key,
                b.last_key
            ));
        }
    }
    if source.rows != target.rows {
        return Err(format!("{} 行数对不上：旧库 {} 行，新库 {} 行", plan.qualified(), source.rows, target.rows));
    }
    Ok(())
}

/// 一张表两边同时算摘要再比（两个线程各读一边）。
fn verify_table(migrator: &postgres::Config, sqlite_dir: &Path, plan: &TablePlan) -> anyhow::Result<(TableDigest, u128)> {
    let started = Instant::now();
    let (source, target) = std::thread::scope(|scope| {
        let source = scope.spawn(|| digest_sqlite(sqlite_dir, plan));
        let target = scope.spawn(|| -> anyhow::Result<TableDigest> {
            let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
            digest_pg(&mut client, plan)
        });
        (source.join().expect("旧库摘要线程"), target.join().expect("新库摘要线程"))
    });
    let (source, target) = (source?, target?);
    compare(plan, &source, &target).map_err(anyhow::Error::msg)?;
    Ok((target, started.elapsed().as_millis()))
}

fn pg_error(error: postgres::Error) -> anyhow::Error {
    match error.as_db_error() {
        Some(db) => anyhow::anyhow!("PostgreSQL：{}{}", db.message(), db.detail().map(|d| format!("（{d}）")).unwrap_or_default()),
        None => anyhow::Error::new(error),
    }
}

// ---------------------------------------------------------------------------------------------
// 搬一张表
// ---------------------------------------------------------------------------------------------

/// 搬一张表（一个事务）：二进制 COPY 灌进去 → 任务队列补租约 → 推自增编号。返回搬进去的行数与旧库「执行中」任务数。
fn copy_table(migrator: &postgres::Config, sqlite_dir: &Path, plan: &TablePlan) -> anyhow::Result<(u64, Option<u64>)> {
    let sqlite = open_source(sqlite_dir, plan.source)?;
    let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
    let mut tx = client.transaction()?;
    let types: Vec<Type> = plan.columns.iter().map(|c| c.kind.pg_type()).collect();
    let mut copied = 0u64;
    {
        let sink = tx.copy_in(&format!("COPY {} ({}) FROM STDIN (FORMAT binary)", plan.qualified(), plan.column_list())).map_err(pg_error)?;
        let mut writer = postgres::binary_copy::BinaryCopyInWriter::new(sink, &types);
        let mut statement = sqlite.prepare(&format!("SELECT {} FROM {}", plan.column_list(), quote(&plan.name)))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            copied += 1;
            let cells = read_sqlite_row(row, plan, copied)?;
            let values: Vec<&(dyn ToSql + Sync)> = cells.iter().zip(&plan.columns).map(|(cell, column)| cell.as_sql(column.kind)).collect();
            writer.write(&values).map_err(pg_error).with_context(|| format!("写 {} 第 {copied} 行", plan.qualified()))?;
        }
        writer.finish().map_err(pg_error).with_context(|| format!("提交 {} 的 COPY", plan.qualified()))?;
    }
    let mut running = None;
    if plan.source == Source::Main && plan.name == "task_queue" {
        let fixed = tx
            .execute(
                "UPDATE task_queue SET claimed_by=$1, lease_until=$2 WHERE state='running' AND lease_until IS NULL",
                &[&MIGRATION_CLAIMER, &EXPIRED_LEASE],
            )
            .map_err(pg_error)?;
        running = Some(fixed);
    }
    reset_sequences(&mut tx, plan)?;
    tx.commit().map_err(pg_error)?;
    Ok((copied, running))
}

/// 把自增编号推到最大值之后（空表重置到 1）。
fn reset_sequences(client: &mut impl postgres::GenericClient, plan: &TablePlan) -> anyhow::Result<()> {
    for column in &plan.identity {
        let sql = format!(
            "SELECT CASE WHEN m IS NULL THEN setval(pg_get_serial_sequence($1, $2), 1, false) ELSE setval(pg_get_serial_sequence($1, $2), m, true) END \
             FROM (SELECT MAX({}) AS m FROM {}) AS t",
            quote(column),
            plan.qualified()
        );
        client.query_one(&sql, &[&plan.qualified(), column]).map_err(pg_error).with_context(|| format!("推 {}.{column} 的自增编号", plan.qualified()))?;
    }
    Ok(())
}

/// 只读演练：读旧库每一行并按新库类型转换（不写）。
fn dry_run_table(sqlite_dir: &Path, plan: &TablePlan) -> anyhow::Result<(u64, Option<u64>)> {
    let sqlite = open_source(sqlite_dir, plan.source)?;
    let mut statement = sqlite.prepare(&format!("SELECT {} FROM {}", plan.column_list(), quote(&plan.name)))?;
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        read_sqlite_row(row, plan, count)?;
    }
    let running = (plan.source == Source::Main && plan.name == "task_queue")
        .then(|| sqlite.query_row("SELECT COUNT(*) FROM task_queue WHERE state='running'", [], |r| r.get::<_, i64>(0)))
        .transpose()?
        .map(|n| n as u64);
    Ok((count, running))
}

fn count_rows(client: &mut Client, table: &str) -> anyhow::Result<u64> {
    let n: i64 = client.query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])?.get(0);
    Ok(n as u64)
}

// ---------------------------------------------------------------------------------------------
// 并发执行
// ---------------------------------------------------------------------------------------------

/// 用 `workers` 个线程跑一批活，按原顺序返回结果；任一出错，其余线程不再领新活，返回第一个错误。
fn run_parallel<T: Sync, R: Send>(items: &[T], workers: usize, job: impl Fn(&T) -> anyhow::Result<R> + Sync) -> anyhow::Result<Vec<R>> {
    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..items.len()).collect());
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    let failed = AtomicBool::new(false);
    let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()).max(1) {
            scope.spawn(|| {
                loop {
                    if failed.load(Ordering::SeqCst) {
                        return;
                    }
                    let Some(index) = queue.lock().expect("活儿队列").pop_front() else { return };
                    match job(&items[index]) {
                        Ok(result) => results.lock().expect("结果")[index] = Some(result),
                        Err(error) => {
                            failed.store(true, Ordering::SeqCst);
                            first_error.lock().expect("错误").get_or_insert(error);
                            return;
                        }
                    }
                }
            });
        }
    });
    if let Some(error) = first_error.into_inner().expect("错误") {
        return Err(error);
    }
    Ok(results.into_inner().expect("结果").into_iter().map(|r| r.expect("每件活都有结果")).collect())
}

// ---------------------------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------------------------

/// 登记行。
#[derive(Debug, Clone)]
pub struct MoveRow {
    pub id: i64,
    pub source_dir: String,
    pub copied_at: Option<String>,
    pub verified_at: Option<String>,
}

/// 最近一次搬数登记。
pub fn latest_move(client: &mut impl postgres::GenericClient) -> anyhow::Result<Option<MoveRow>> {
    Ok(client
        .query_opt("SELECT id, source_dir, copied_at, verified_at FROM data_moves ORDER BY id DESC LIMIT 1", &[])?
        .map(|r| MoveRow { id: r.get(0), source_dir: r.get(1), copied_at: r.get(2), verified_at: r.get(3) }))
}

fn canonical_dir(dir: &Path) -> anyhow::Result<String> {
    Ok(dir.canonicalize().with_context(|| format!("旧数据目录 {} 不存在", dir.display()))?.display().to_string())
}

/// 连迁移账号、核对新库表结构已是最新、拿咨询锁。
fn connect_locked(migrator: &postgres::Config) -> anyhow::Result<Client> {
    let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
    pg::verify_schema(&mut client, &pg::main_migrations()).context("新库表结构不是最新：先跑 equip-inspection main pg migrate")?;
    let locked: bool = client.query_one("SELECT pg_try_advisory_lock($1)", &[&ADVISORY_KEY])?.get(0);
    ensure!(locked, "另一个搬数命令正在跑（咨询锁被占），不能同时搬");
    Ok(client)
}

/// 搬数（或只读演练）并校验。
pub fn run(migrator: &postgres::Config, options: &Options) -> anyhow::Result<MoveReport> {
    let dir = &options.sqlite_dir;
    let source_dir = canonical_dir(dir)?;
    check_source(dir)?;
    let mut client = connect_locked(migrator)?;
    let plan = build_plan(&mut client, dir)?;
    for table in &plan.pg_only {
        ensure!(count_rows(&mut client, table)? == 0, "{table} 是新库独有的表，搬数前应为空，现在有数据");
    }
    let mut report = MoveReport { source_dir: source_dir.clone(), dry_run: options.dry_run, ..Default::default() };

    if options.dry_run {
        let started = Instant::now();
        for level in &plan.levels {
            let results = run_parallel(level, options.workers, |table| {
                let t = Instant::now();
                let (rows, running) = dry_run_table(dir, table)?;
                Ok(TableReport {
                    table: table.qualified(),
                    source_rows: rows,
                    action: "dry-run".into(),
                    copy_ms: t.elapsed().as_millis(),
                    running_tasks_fixed: running,
                    ..Default::default()
                })
            })?;
            report.tables.extend(results);
        }
        report.copy_seconds = started.elapsed().as_secs_f64();
        report.total_rows = report.tables.iter().map(|t| t.source_rows).sum();
        return Ok(report);
    }

    // 登记：没有就新登记（要求新库全空）；有未完成的就续搬（同一个旧数据目录）；最近一次已校验通过就拒绝再搬
    let existing = latest_move(&mut client)?;
    let move_id = match existing {
        Some(row) if row.verified_at.is_some() => {
            bail!("第 {} 次搬数已在 {} 校验通过，新库已在用，不能再搬；要重来请重建空库", row.id, row.verified_at.unwrap_or_default())
        }
        Some(row) => {
            ensure!(row.source_dir == source_dir, "上次没搬完的是 {}，这次给的是 {}：续搬必须用同一个旧数据目录", row.source_dir, source_dir);
            tracing::info!(move_id = row.id, "接着上次没搬完的继续");
            row.id
        }
        None => {
            for table in plan.tables() {
                ensure!(count_rows(&mut client, &table.qualified())? == 0, "新库的 {} 已有数据：搬数只往空库里搬（先重建空库再来）", table.qualified());
            }
            client.query_one("INSERT INTO data_moves(source_dir, started_at) VALUES ($1, $2) RETURNING id", &[&source_dir, &crate::store::now_text()])?.get(0)
        }
    };
    report.move_id = Some(move_id);
    let stamp_before = source_stamp(dir);

    // 搬：逐层，同层并发；已有数据的表先校验，一致跳过
    let copy_started = Instant::now();
    let mut by_table: BTreeMap<String, TableReport> = BTreeMap::new();
    for level in &plan.levels {
        let results = run_parallel(level, options.workers, |table| {
            let mut probe = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
            let existing_rows = count_rows(&mut probe, &table.qualified())?;
            drop(probe);
            if existing_rows > 0 {
                let (digest, verify_ms) = verify_table(migrator, dir, table).with_context(|| format!("{} 上次已搬进一部分数据但和旧库对不上，要重建空库再搬", table.qualified()))?;
                return Ok(TableReport {
                    table: table.qualified(),
                    source_rows: digest.rows,
                    target_rows: digest.rows,
                    action: "skipped".into(),
                    verify_ms,
                    ..Default::default()
                });
            }
            let t = Instant::now();
            let (rows, running) = copy_table(migrator, dir, table)?;
            tracing::info!(table = %table.qualified(), rows, "搬完一张表");
            Ok(TableReport {
                table: table.qualified(),
                source_rows: rows,
                target_rows: rows,
                action: if rows == 0 { "empty".into() } else { "copied".into() },
                copy_ms: t.elapsed().as_millis(),
                running_tasks_fixed: running,
                ..Default::default()
            })
        })?;
        for result in results {
            by_table.insert(result.table.clone(), result);
        }
    }
    report.copy_seconds = copy_started.elapsed().as_secs_f64();
    client.execute("UPDATE data_moves SET copied_at=COALESCE(copied_at, $2) WHERE id=$1", &[&move_id, &crate::store::now_text()])?;

    // 校验：全部表并发
    let verify_started = Instant::now();
    verify_all(migrator, dir, &plan, options.workers, &mut by_table)?;
    report.verify_seconds = verify_started.elapsed().as_secs_f64();
    report.tables = by_table.into_values().collect();
    report.total_rows = report.tables.iter().map(|t| t.source_rows).sum();

    let stamp_after = source_stamp(dir);
    ensure!(
        stamp_before == stamp_after,
        "搬数过程中旧库文件变了（大小或修改时间），旧版没停干净：这次不认。停掉旧版全部进程，重建空库再搬"
    );
    report.analyze_seconds = analyze(&mut client)?;
    let verified_at = crate::store::now_text();
    report.verified_at = Some(verified_at.clone());
    let json = serde_json::to_string(&report)?;
    // 校验通过后、记「已校验」的同一事务里，把旧库搬来的全厂补充上报开关拆给各事业部（#35，迁移第 8 版的同一个拆分函数）：
    // 空库先迁到最新、再搬进旧库的全厂一行，迁移时拆不到，只能在这里拆；同一事务提交，不会出现「已校验但没拆」或拆了两次。
    // 拆分只写新表与老表的 split_at 列（旧库没有这一列，不参与对账），搬来的列不动，之后再跑只校验照样一致。
    let mut tx = client.transaction()?;
    let split = crate::collector_settings::pg::split_legacy_switches(&mut tx, &verified_at, "系统（搬数，工单 #35）")?;
    tx.execute("UPDATE data_moves SET verified_at=$2, report_json=$3 WHERE id=$1 AND verified_at IS NULL", &[&move_id, &verified_at, &json])?;
    tx.commit()?;
    if split > 0 {
        tracing::info!(rows = split, "旧库的全厂补充上报开关已按事业部拆开（#35）");
    }
    Ok(report)
}

/// 搬完、开门之前收集一遍统计信息（#47 规模实测：300 台 × 一年刚搬完不做这一步，摆渡导入一条要 1.5–1.8 秒、
/// 同设备网页写跟着等 1.8 秒，自动清理进程补上统计后降到几十毫秒）。只读统计、不改数据，返回耗时（秒）。
fn analyze(client: &mut postgres::Client) -> anyhow::Result<f64> {
    let started = Instant::now();
    client.batch_execute("ANALYZE").context("搬数后收集统计信息（ANALYZE）")?;
    Ok(started.elapsed().as_secs_f64())
}

fn verify_all(
    migrator: &postgres::Config,
    dir: &Path,
    plan: &Plan,
    workers: usize,
    by_table: &mut BTreeMap<String, TableReport>,
) -> anyhow::Result<()> {
    let tables: Vec<&TablePlan> = plan.tables().collect();
    let results = run_parallel(&tables, workers, |table| {
        let (digest, ms) = verify_table(migrator, dir, table)?;
        Ok((table.qualified(), digest, ms))
    })?;
    for (name, digest, ms) in results {
        let entry = by_table.entry(name.clone()).or_insert_with(|| TableReport { table: name, action: "verified".into(), ..Default::default() });
        entry.source_rows = digest.rows;
        entry.target_rows = digest.rows;
        entry.verify_ms += ms;
        entry.digest = digest.short();
    }
    Ok(())
}

/// 只校验（搬完之后随时可以再跑）。搬完未校验的登记行校验通过后记上切换时刻。
pub fn verify_only(migrator: &postgres::Config, options: &Options) -> anyhow::Result<MoveReport> {
    let dir = &options.sqlite_dir;
    let mut client = connect_locked(migrator)?;
    let row = latest_move(&mut client)?.context("新库里没有搬数登记，还没搬过")?;
    ensure!(row.copied_at.is_some(), "第 {} 次搬数还没搬完，先跑 equip-inspection main migrate-to-pg 接着搬", row.id);
    let plan = build_plan(&mut client, dir)?;
    let mut by_table = BTreeMap::new();
    let started = Instant::now();
    verify_all(migrator, dir, &plan, options.workers, &mut by_table)?;
    let mut report = MoveReport {
        move_id: Some(row.id),
        source_dir: canonical_dir(dir)?,
        tables: by_table.into_values().collect(),
        verify_seconds: started.elapsed().as_secs_f64(),
        verified_at: row.verified_at.clone(),
        ..Default::default()
    };
    report.total_rows = report.tables.iter().map(|t| t.source_rows).sum();
    if row.verified_at.is_none() {
        report.analyze_seconds = analyze(&mut client)?;
        let verified_at = crate::store::now_text();
        report.verified_at = Some(verified_at.clone());
        let json = serde_json::to_string(&report)?;
        client.execute("UPDATE data_moves SET verified_at=$2, report_json=$3 WHERE id=$1 AND verified_at IS NULL", &[&row.id, &verified_at, &json])?;
    }
    Ok(report)
}
