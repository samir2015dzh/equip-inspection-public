//! 带「每连接预编译语句缓存」的 PostgreSQL 同步客户端（性能重做）。
//!
//! 为什么要包这一层：`postgres` 库按 SQL 文本执行时，每条语句都要先让数据库解析、描述一遍（多一次往返），再绑定执行。
//! 主系统一页网页十来条语句、导入一条记录几十条语句，翻来覆去就是那几百种写法；同一条连接第二次用到同一种写法就留住
//! 解析结果，以后只剩「绑定执行」一次往返。数据库在另一台机器上时省得更多（每条少等一次网络来回）。
//!
//! 对外名字与 `postgres` 库完全一致（[`Client`]、[`Transaction`]、[`GenericClient`]、[`Config`]），使用方在 Cargo.toml 里把依赖名
//! 写成 `postgres` 即可，业务代码不用改。没有包的方法（COPY、取消令牌等）经 `Deref` 直接落到原库。
//!
//! 约定：
//!   - 只缓存**第二次**见到的写法：偶尔跑一次的语句（报表、一次性排障）不占数据库内存；
//!   - 每条连接最多留 [`CACHE_LIMIT`] 种，满了整批清掉重来（主系统固定写法约三百种、一条连接常用的只有几十种，实际很少清）；
//!   - 数值都走参数，拼进文本的只有固定片段与占位符，写法数有限（工单 #90 的防拼接检查看着这条）；
//!   - 别的进程改了表结构、缓存的语句对不上了（SQLSTATE 0A000 / 26000）：清掉缓存；单条执行的当场重试一次，
//!     事务里的由写事务入口整体重跑（`pg::write_tx`）。

pub use driver::{binary_copy, config, IsolationLevel, NoTls, Row, SimpleQueryMessage, Statement, error, fallible_iterator, types};
pub use error::Error;

use driver::types::{BorrowToSql, ToSql};
use error::SqlState;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::str::FromStr;

/// 每条连接最多留几种语句。
pub const CACHE_LIMIT: usize = 200;

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

/// 一条连接的语句缓存：`None` = 见过一次还没预编译。
#[derive(Default)]
struct Cache(HashMap<Box<str>, Option<Statement>>);

impl Cache {
    /// 这种写法是否已经预编译好；头一回见先记一笔，第二回才让 `prepare` 去编。
    fn get(&mut self, sql: &str, prepare: impl FnOnce() -> Result<Statement, Error>) -> Result<Option<Statement>, Error> {
        match self.0.get_mut(sql) {
            Some(Some(statement)) => Ok(Some(statement.clone())),
            Some(slot) => {
                let statement = prepare()?;
                *slot = Some(statement.clone());
                Ok(Some(statement))
            }
            None => {
                if self.0.len() >= CACHE_LIMIT {
                    self.0.clear();
                }
                self.0.insert(sql.into(), None);
                Ok(None)
            }
        }
    }

    /// 语句缓存因表结构变化失效时清掉，返回是否属于这种错误。
    fn stale(&mut self, error: &Error) -> bool {
        let stale = is_stale_statement(error);
        if stale {
            self.0.clear();
        }
        stale
    }
}

/// 是不是「缓存的语句对不上现在的表结构」：0A000（缓存计划的结果列变了）、26000（预编译语句不在了）。
pub fn is_stale_statement(error: &Error) -> bool {
    matches!(error.code(), Some(code) if *code == SqlState::FEATURE_NOT_SUPPORTED || *code == SqlState::INVALID_SQL_STATEMENT_NAME)
}

/// 连接参数。
#[derive(Clone, Debug)]
pub struct Config(driver::Config);

impl Config {
    /// 空参数。
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Config(driver::Config::new())
    }

    /// 连库。
    pub fn connect(&self, tls: NoTls) -> Result<Client, Error> {
        Ok(Client { cache: Cache::default(), inner: self.0.connect(tls)? })
    }
}

impl FromStr for Config {
    type Err = Error;
    fn from_str(text: &str) -> Result<Self, Error> {
        text.parse().map(Config)
    }
}

impl Deref for Config {
    type Target = driver::Config;
    fn deref(&self) -> &driver::Config {
        &self.0
    }
}

impl DerefMut for Config {
    fn deref_mut(&mut self) -> &mut driver::Config {
        &mut self.0
    }
}

/// 一条连接。
pub struct Client {
    // 先于连接释放：缓存里的语句析构时要经连接发「关闭语句」
    cache: Cache,
    inner: driver::Client,
}

/// 一个事务。
pub struct Transaction<'a> {
    inner: driver::Transaction<'a>,
    cache: &'a mut Cache,
}

/// 事务参数（隔离级别、只读）。
pub struct TransactionBuilder<'a> {
    inner: driver::TransactionBuilder<'a>,
    cache: &'a mut Cache,
}

/// 连接与事务共有的执行方法。
pub trait GenericClient {
    /// 取全部行。
    fn query(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>, Error>;
    /// 应恰好一行。
    fn query_one(&mut self, sql: &str, params: Params<'_>) -> Result<Row, Error>;
    /// 应至多一行。
    fn query_opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>, Error>;
    /// 执行，返回影响行数。
    fn execute(&mut self, sql: &str, params: Params<'_>) -> Result<u64, Error>;
    /// 一次执行多条（不带参数）。
    fn batch_execute(&mut self, sql: &str) -> Result<(), Error>;
    /// 开事务（在事务里则是保存点）。
    fn transaction(&mut self) -> Result<Transaction<'_>, Error>;
}

/// 连接与事务的执行方法写法相同：有缓存用缓存，没有照原样执行。`$retry`：语句失效时能否当场重试（事务已作废，不能）。
macro_rules! cached {
    ($self:ident, $sql:ident, $method:ident, $params:ident, $retry:expr) => {{
        let inner = &mut $self.inner;
        let outcome = match $self.cache.get($sql, || inner.prepare($sql)) {
            Ok(Some(statement)) => $self.inner.$method(&statement, $params),
            Ok(None) => $self.inner.$method($sql, $params),
            Err(error) => Err(error),
        };
        match outcome {
            Err(error) if $self.cache.stale(&error) && $retry => $self.inner.$method($sql, $params),
            other => other,
        }
    }};
}

macro_rules! executors {
    ($type:ty, $retry:expr) => {
        impl $type {
            /// 取全部行。
            pub fn query(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>, Error> {
                cached!(self, sql, query, params, $retry)
            }
            /// 应恰好一行。
            pub fn query_one(&mut self, sql: &str, params: Params<'_>) -> Result<Row, Error> {
                cached!(self, sql, query_one, params, $retry)
            }
            /// 应至多一行。
            pub fn query_opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>, Error> {
                cached!(self, sql, query_opt, params, $retry)
            }
            /// 执行，返回影响行数。
            pub fn execute(&mut self, sql: &str, params: Params<'_>) -> Result<u64, Error> {
                cached!(self, sql, execute, params, $retry)
            }
            /// 一次执行多条（不带参数，不进缓存）。
            pub fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
                self.inner.batch_execute(sql)
            }
            /// 逐行取（大结果不整批放内存，不进缓存）。
            pub fn query_raw<P, I>(&mut self, sql: &str, params: I) -> Result<driver::RowIter<'_>, Error>
            where
                P: BorrowToSql,
                I: IntoIterator<Item = P>,
                I::IntoIter: ExactSizeIterator,
            {
                self.inner.query_raw(sql, params)
            }
        }

        impl GenericClient for $type {
            fn query(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>, Error> {
                self.query(sql, params)
            }
            fn query_one(&mut self, sql: &str, params: Params<'_>) -> Result<Row, Error> {
                self.query_one(sql, params)
            }
            fn query_opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>, Error> {
                self.query_opt(sql, params)
            }
            fn execute(&mut self, sql: &str, params: Params<'_>) -> Result<u64, Error> {
                self.execute(sql, params)
            }
            fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
                self.batch_execute(sql)
            }
            fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
                Ok(Transaction { inner: self.inner.transaction()?, cache: &mut self.cache })
            }
        }
    };
}

executors!(Client, true);
executors!(Transaction<'_>, false);

impl Client {
    /// 按连接串连库。
    pub fn connect(url: &str, tls: NoTls) -> Result<Client, Error> {
        url.parse::<Config>()?.connect(tls)
    }

    /// 开事务。
    pub fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        Ok(Transaction { inner: self.inner.transaction()?, cache: &mut self.cache })
    }

    /// 开带参数的事务。
    pub fn build_transaction(&mut self) -> TransactionBuilder<'_> {
        TransactionBuilder { inner: self.inner.build_transaction(), cache: &mut self.cache }
    }

    /// 已缓存的语句数（测试与巡检用）。
    pub fn cached_statements(&self) -> usize {
        self.cache.0.values().filter(|slot| slot.is_some()).count()
    }
}

impl Transaction<'_> {
    /// 提交。
    pub fn commit(self) -> Result<(), Error> {
        self.inner.commit()
    }

    /// 回滚。
    pub fn rollback(self) -> Result<(), Error> {
        self.inner.rollback()
    }
}

impl<'a> TransactionBuilder<'a> {
    /// 隔离级别。
    pub fn isolation_level(self, level: IsolationLevel) -> Self {
        Self { inner: self.inner.isolation_level(level), cache: self.cache }
    }

    /// 是否只读。
    pub fn read_only(self, read_only: bool) -> Self {
        Self { inner: self.inner.read_only(read_only), cache: self.cache }
    }

    /// 开事务。
    pub fn start(self) -> Result<Transaction<'a>, Error> {
        Ok(Transaction { inner: self.inner.start()?, cache: self.cache })
    }
}

impl Deref for Client {
    type Target = driver::Client;
    fn deref(&self) -> &driver::Client {
        &self.inner
    }
}

impl DerefMut for Client {
    fn deref_mut(&mut self) -> &mut driver::Client {
        &mut self.inner
    }
}

impl<'a> Deref for Transaction<'a> {
    type Target = driver::Transaction<'a>;
    fn deref(&self) -> &driver::Transaction<'a> {
        &self.inner
    }
}

impl<'a> DerefMut for Transaction<'a> {
    fn deref_mut(&mut self) -> &mut driver::Transaction<'a> {
        &mut self.inner
    }
}

/// r2d2 连接池用的建连器（缓存跟着连接走，连接归还后下一个请求接着用）。
pub struct Manager(pub Config);

impl r2d2::ManageConnection for Manager {
    type Connection = Client;
    type Error = Error;

    fn connect(&self) -> Result<Client, Error> {
        self.0.connect(NoTls)
    }

    fn is_valid(&self, client: &mut Client) -> Result<(), Error> {
        client.inner.simple_query("").map(|_| ())
    }

    fn has_broken(&self, client: &mut Client) -> bool {
        client.is_closed()
    }
}
