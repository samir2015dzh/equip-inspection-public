//! 事业部范围过滤与拼条件参数的 PostgreSQL 写法（工单 #43；迁移期间与 SQLite 版 `Scope::sql` 并存）。
//!
//! SQLite 版按事业部个数拼 `IN (?,?,…)`；这里改成一个数组参数 `= ANY($n)`：语句文本不随事业部个数变，
//! 预编译语句可复用。[`SqlArgs`] 收集动态条件的参数并给出 `$n` 序号，拼条件的地方不用自己数位置。

use super::Scope;
use postgres::types::ToSql;

/// 动态拼条件时收集参数：`push` 一个值，返回它的占位符（`$1`、`$2`……）。
#[derive(Default)]
pub struct SqlArgs {
    values: Vec<Box<dyn ToSql + Sync + Send>>,
}

impl SqlArgs {
    /// 空参数表。
    pub fn new() -> SqlArgs {
        SqlArgs::default()
    }

    /// 追加一个参数，返回它的占位符。
    pub fn push(&mut self, value: impl ToSql + Sync + Send + 'static) -> String {
        self.values.push(Box::new(value));
        format!("${}", self.values.len())
    }

    /// 交给 `query` 的参数切片。
    pub fn as_params(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.values.iter().map(|v| v.as_ref() as &(dyn ToSql + Sync)).collect()
    }
}

impl Scope {
    /// 范围过滤片段（PostgreSQL）：全厂为空串；限定时「AND 列 = ANY($n)」；限定为空列表时「AND FALSE」（一条都不给）。
    pub fn pg_filter(&self, column: &str, args: &mut SqlArgs) -> String {
        match &self.divisions {
            None => String::new(),
            Some(list) if list.is_empty() => " AND FALSE".into(),
            Some(list) => format!(" AND {column} = ANY({})", args.push(list.clone())),
        }
    }
}
