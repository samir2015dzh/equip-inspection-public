//! 工单 #89 验收测试（主系统部分）：摆渡流水只清过期的心跳行；点检记录按日期查走得上索引。

use crate::tests_pgweb::pg_fixture;
use chrono::Duration;
use ei_core::calendar::{factory_now, moment_text};

#[test]
fn 摆渡流水只清九十天前的心跳行_其余流水与重复投递过的不动() {
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let at = |days: i64| moment_text(&(now - Duration::days(days)));
    let mut client = fx.client();
    let mut add = |name: &str, pkg: &str, result: &str, days: i64| {
        client
            .execute("INSERT INTO ferry_imports(filename, pkg_id, kind, result, detail, imported_at) VALUES ($1,$2,'heartbeat',$3,'',$4)", &[&name, &pkg, &result, &at(days)])
            .expect("流水");
    };
    add("旧心跳", "p1", "心跳", 91);
    add("近的心跳", "p2", "心跳", 89);
    add("旧的导入", "p3", "导入", 400);
    add("旧的拒收", "p4", "拒收", 400);
    add("又被投递过的心跳", "p5", "心跳", 200);
    add("又被投递过的心跳", "p5", "重复", 1);
    client
        .execute("INSERT INTO ferry_imports(filename, pkg_id, kind, result, detail, imported_at) SELECT 'b' || g, 'b' || g, 'heartbeat', '心跳', '', $1 FROM generate_series(1, 4500) g", &[&at(300)])
        .expect("积下的心跳");
    assert_eq!(crate::ferry_import::pg::purge_heartbeat_imports(&mut client, &now).expect("清理"), 4501, "积下的分几批一轮清完");
    let left: Vec<String> = client.query("SELECT pkg_id FROM ferry_imports ORDER BY id", &[]).expect("剩下的").iter().map(|row| row.get(0)).collect();
    assert_eq!(left, ["p2", "p3", "p4", "p5", "p5"]);
    assert_eq!(crate::ferry_import::pg::purge_heartbeat_imports(&mut client, &now).expect("再清"), 0);
}

/// 点检记录按一天的日期查，只读那一天附近的几页，不随历史数据变多而变慢（#89 ⑤，清单页与只读接口都靠它）。
///
/// 量的是真正读了多少页，不认索引名字：PostgreSQL 18 会「跳着扫」，台数少时挑 `idx_submissions_shift` 也只读几页，
/// 照样对。也不能只看「索引条件里有没有日期」：日期不是联合索引的第一列时，
/// 条件照样写在那里，实际却可能把整条索引读一遍。
#[test]
fn 点检记录按日期查只读那一天的几页() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    // 200 台设备各 100 天、每天一条，按日期先后入库（现场的记录就是一天天进来的，同一天的挨着放）。
    // 台数要多：只有一台时，按「设备 + 日期」的索引也能直接翻到那一天，丢了日期索引也看不出来
    client
        .batch_execute("INSERT INTO devices(code, name, division, qr_token, created_at) \
             SELECT 'T89-' || g, '量页数用', '精密加工事业部', 't89-' || g, 't' FROM generate_series(1, 200) g")
        .expect("造设备");
    client
        .execute(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             SELECT d.id || '-' || day, d.id, to_char(DATE '2025-01-01' + day, 'YYYY-MM-DD'), 'early', 1, 'current', '张三', 't', 'on_time', 't', '采集端', d.division \
             FROM generate_series(0, 99) day, devices d WHERE d.code LIKE 'T89-%' ORDER BY day, d.id",
            &[],
        )
        .expect("造数");
    // VACUUM 顺带更新统计；不留「这一行别人看不看得见」的待办，页数每次都一样
    fx.test_db.migrator_client().batch_execute("VACUUM ANALYZE submissions").expect("统计");
    // 与清单页（web/pages.rs records_page）、只读接口（api/pg.rs）同一种写法
    let (pages, plan) = pages_read(&mut client, "s.biz_date>='2025-03-01' AND s.biz_date<='2025-03-01'");
    // 实测 8 页（PostgreSQL 16 与 18 相同），留到 20 页；丢了日期索引要整表读 445 页，或读一百二十页左右的「设备 + 日期」索引
    assert!(pages <= 20, "查一天读了 {pages} 页，没有按日期收窄：\n{plan}");
    // 标尺：日期外面套一层运算就用不上索引，这个量法要能看出来
    let (all_pages, plan) = pages_read(&mut client, "s.biz_date || ''='2025-03-01'");
    assert!(all_pages > 100, "标尺：全读本该远不止 {all_pages} 页：\n{plan}");
}

/// 数一遍满足条件的点检记录，回「读了多少页、执行计划」。
fn pages_read(client: &mut postgres::Client, condition: &str) -> (i64, String) {
    let plan = client
        .query(&format!("EXPLAIN (ANALYZE, BUFFERS) SELECT COUNT(*) FROM submissions s WHERE {condition}"), &[])
        .expect("查询计划")
        .iter()
        .map(|row| row.get::<_, String>(0))
        .collect::<Vec<_>>()
        .join("\n");
    // 最上面一个节点的 Buffers 是整条语句的合计：shared hit=命中缓存的页数 read=从盘上读的页数
    let buffers = plan.lines().find(|line| line.trim_start().starts_with("Buffers: shared")).expect("页数").to_string();
    let count = |name: &str| buffers.split_whitespace().find_map(|part| part.strip_prefix(name)).map_or(0, |n| n.parse::<i64>().expect("页数"));
    (count("hit=") + count("read="), plan)
}
