//! 主系统通用小工具的 PostgreSQL 版（工单 #42）：操作留痕、系统内通知、标红。
//!
//! 口径见上一级 `crate::store`；常量、风险分级、取时刻等纯函数直接用上一级的。
//! 三个函数都会写库，只收 `postgres::Transaction`，在 `crate::pg::write_tx` 的事务体里调用（事务体可能被整段重跑，这几条写入随事务一起回滚，不会多写）。

use super::{classify_risk, now_text};
use postgres::Transaction;

/// 写一条操作留痕（audit_log 只追加，改删被触发器与权限两道拦住）。
pub fn audit(tx: &mut Transaction<'_>, actor: &str, action: &str, detail: &str) -> anyhow::Result<()> {
    tx.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ($1,$2,$3,$4)", &[&now_text(), &actor, &action, &detail])?;
    Ok(())
}

/// 发一条系统内通知（业务规格 第 2 条）。dedupe_key 相同的只发一次（改单不重复通知）。
pub fn notify(
    tx: &mut Transaction<'_>,
    kind: &str,
    title: &str,
    body: &str,
    device_id: Option<i64>,
    division: Option<&str>,
    dedupe_key: Option<&str>,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO notifications(kind, title, body, device_id, division, dedupe_key, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7) \
         ON CONFLICT (dedupe_key) DO NOTHING",
        &[&kind, &title, &body, &device_id, &division, &dedupe_key, &now_text()],
    )?;
    Ok(())
}

/// 标红：进待复核清单，产生时即定风险等级（#11 第 3 条）。
pub fn add_flag(tx: &mut Transaction<'_>, submission_id: i64, device_id: i64, kind: &str, detail: &str) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) VALUES ($1,$2,$3,$4,$5,$6)",
        &[&submission_id, &device_id, &kind, &detail, &now_text(), &classify_risk(kind, detail)],
    )?;
    Ok(())
}

/// 大清单的总条数：触发器记的账（schema_v1.sql 的 list_totals），不扫表。`list` 见表注释；`division`、`team` 给了就只数那一部分。
pub fn list_total(db: &mut impl postgres::GenericClient, list: &str, divisions: Option<&[String]>, team: Option<&str>) -> anyhow::Result<i64> {
    let row = db.query_one(
        "SELECT COALESCE(sum(total), 0)::bigint FROM list_totals WHERE list=$1 AND ($2::text[] IS NULL OR division = ANY($2)) AND ($3::text IS NULL OR team=$3)",
        &[&list, &divisions, &team],
    )?;
    Ok(row.try_get(0)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg::testing::TestDb;
    use crate::pg::write_tx;

    #[test]
    fn 留痕通知标红_写得进_通知按去重键只发一次() {
        let Some(db) = TestDb::create() else { return };
        let mut client = db.app_client();
        client
            .batch_execute("INSERT INTO devices(code, division, qr_token, created_at) VALUES ('M-1','一部','t1','2026-12-13T08:00:00+08:00')")
            .expect("建设备");
        let device_id: i64 = client.query_one("SELECT id FROM devices", &[]).unwrap().get(0);
        client
            .batch_execute(&format!(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
                 VALUES ('u-00000001',{device_id},'2026-12-13','day',1,'current','甲','2026-12-13T08:00:00+08:00','on_time','2026-12-13T08:00:00+08:00','collector','一部')"
            ))
            .expect("建提交");
        let submission_id: i64 = client.query_one("SELECT id FROM submissions", &[]).unwrap().get(0);
        for _ in 0..2 {
            write_tx(&mut client, "测试", |tx| {
                audit(tx, "甲", "测试", "x")?;
                notify(tx, "提醒", "标题", "正文", Some(device_id), Some("一部"), Some("k1"))?;
                notify(tx, "提醒", "标题", "正文", None, None, None)?;
                add_flag(tx, submission_id, device_id, crate::store::FLAG_ABNORMAL_TO_NORMAL, "x")?;
                Ok(())
            })
            .expect("写");
        }
        let mut count = |sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
        assert_eq!(count("SELECT COUNT(*) FROM audit_log"), 2);
        assert_eq!(count("SELECT COUNT(*) FROM notifications WHERE dedupe_key='k1'"), 1, "同去重键只发一次");
        assert_eq!(count("SELECT COUNT(*) FROM notifications WHERE dedupe_key IS NULL"), 2, "不带去重键的照发");
        assert_eq!(count("SELECT COUNT(*) FROM flags WHERE risk='high'"), 2);
    }
}
