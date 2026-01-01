//! 测试用：把 SQLite 库里的行原样抄进 PostgreSQL（#42 用 SQLite 版的业务流程造数据，再拿 PostgreSQL 版重算对拍）。
//!
//! 按 PostgreSQL 表的列清单逐列取值：BIGINT ← 整数、DOUBLE PRECISION ← 实数、TEXT ← 文本；主键照抄，抄完把自增序列推到最大值之后。
//! 只给测试用，不是 #45 的正式搬数据工具（那个要分批、校验、断点续传）。

use postgres::Client;
use postgres::types::ToSql;
use rusqlite::Connection;
use rusqlite::types::Value;

/// 抄一张表里满足 `filter`（SQLite 的 WHERE 子句，空串 = 全表）的行；PostgreSQL 里主键已有的跳过。返回抄进去的行数。
pub fn copy_rows(sqlite: &Connection, pg: &mut Client, table: &str, filter: &str) -> u64 {
    let sqlite_cols: std::collections::HashSet<String> = sqlite
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("取 SQLite 列清单")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("取 SQLite 列清单")
        .collect::<Result<_, _>>()
        .expect("取 SQLite 列清单");
    let columns: Vec<(String, String)> = pg
        .query(
            "SELECT column_name::text, data_type::text FROM information_schema.columns WHERE table_schema='public' AND table_name=$1 ORDER BY ordinal_position",
            &[&table],
        )
        .expect("取列清单")
        .iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
        .filter(|(name, _)| sqlite_cols.contains(name))
        .collect();
    assert!(!columns.is_empty(), "PostgreSQL 与 SQLite 里没有共同列：{table}");
    let names: Vec<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
    let select = format!("SELECT {} FROM {table}{}", names.join(", "), if filter.is_empty() { String::new() } else { format!(" WHERE {filter}") });
    let placeholders: Vec<String> = (1..=columns.len()).map(|i| format!("${i}")).collect();
    let insert = format!("INSERT INTO {table}({}) VALUES ({}) ON CONFLICT DO NOTHING", names.join(", "), placeholders.join(", "));
    let mut statement = sqlite.prepare(&select).expect("SQLite 取行");
    let rows: Vec<Vec<Value>> = statement
        .query_map([], |row| (0..columns.len()).map(|i| row.get::<_, Value>(i)).collect())
        .expect("SQLite 取行")
        .collect::<Result<_, _>>()
        .expect("SQLite 取行");
    let mut copied = 0;
    for row in rows {
        let values: Vec<Box<dyn ToSql + Sync>> = row
            .into_iter()
            .zip(&columns)
            .map(|(value, (name, kind))| -> Box<dyn ToSql + Sync> {
                match (kind.as_str(), value) {
                    ("bigint", Value::Null) => Box::new(None::<i64>),
                    ("bigint", Value::Integer(v)) => Box::new(v),
                    ("double precision", Value::Null) => Box::new(None::<f64>),
                    ("double precision", Value::Real(v)) => Box::new(v),
                    ("double precision", Value::Integer(v)) => Box::new(v as f64),
                    ("text", Value::Null) => Box::new(None::<String>),
                    ("text", Value::Text(v)) => Box::new(v),
                    ("text", Value::Integer(v)) => Box::new(v.to_string()),
                    (kind, value) => panic!("{table}.{name}：PostgreSQL 列类型 {kind} 对不上 SQLite 的值 {value:?}"),
                }
            })
            .collect();
        let params: Vec<&(dyn ToSql + Sync)> = values.iter().map(|v| v.as_ref()).collect();
        copied += pg.execute(&insert, &params).unwrap_or_else(|error| panic!("抄 {table} 一行：{error}"));
    }
    if names.contains(&"id") {
        pg.execute(&format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), GREATEST((SELECT COALESCE(MAX(id), 0) FROM {table}), 1))"), &[])
            .expect("推自增序列");
    }
    copied
}
