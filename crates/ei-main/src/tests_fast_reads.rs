//! 提速改写过的读法，结果要与直白写法一致：点检记录按签名搜、总条数记账、采集端设置的留痕、预编译语句缓存。

use crate::tests_pgweb::{pg_fixture, pg_visit};
use axum::http::StatusCode;

/// 点检记录页：先跳着取有哪些签名再按签名找，与逐条模糊匹配的条数一致；关键字里的 `%`、`_` 当普通字符。
#[test]
fn 点检记录按签名搜_条数与逐条匹配一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    fx.client()
        .execute(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division, team) \
             SELECT 'fast'||g, $1, to_char(DATE '2025-01-01' + g, 'YYYY-MM-DD'), 'early', 1, 'current', (ARRAY['张三','张三丰','Li_4','li%5','王五',''])[g%6+1], 't', 'on_time', 't', '采集端', $2, $3 \
             FROM generate_series(1, 300) g",
            &[&device.id, &device.division, &device.team],
        )
        .expect("造数");
    for (keyword, pattern) in [("张三", "%张三%"), ("li", "%li%"), ("_", r"%\_%"), ("%", r"%\%%"), ("赵六", "%赵六%")] {
        let expected: i64 = fx
            .client()
            .query_one("SELECT COUNT(*) FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.signer ILIKE $1 OR d.code ILIKE $1 OR d.name ILIKE $1", &[&pattern])
            .expect("数")
            .get(0);
        let query: String = keyword.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/records?q={query}"), None, None);
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(&format!("共 {expected} 条")), "搜「{keyword}」应有 {expected} 条");
    }
}

/// 不带筛选的「共 N 条」读记好的账；账号只看一个事业部时只数那个事业部的，设备调拨走了的旧记录仍按记录固化的归属数。
#[test]
fn 点检记录总条数按记账取_各账号看到的与逐条数一致() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    for (code, count) in [("101-01", 70), ("101-02", 40), ("201-01", 25)] {
        let device = fx.device(code);
        client
            .execute(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division, team) \
                 SELECT $1||'-'||g, $2, to_char(DATE '2025-01-01' + g, 'YYYY-MM-DD'), 'early', 1, 'current', '甲', 't', 'on_time', 't', '采集端', $3, $4 FROM generate_series(1, $5) g",
                &[&code, &device.id, &device.division, &device.team, &count],
            )
            .expect("造数");
    }
    let (home, other) = (fx.device("101-01").division, fx.device("201-01").division);
    client.execute("UPDATE devices SET division=$1, team='' WHERE code='101-02'", &[&other]).expect("调拨");
    let total = |user: &str, path: &str| -> i64 {
        let (_, page) = pg_visit(&fx, Some(user), "GET", path, None, None);
        let text = page.split("共 ").nth(1).and_then(|rest| rest.split(" 条").next()).expect("总条数").to_string();
        text.parse().expect("数字")
    };
    let of = |division: &str| fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE division='{division}'"));
    assert_eq!(total("it_admin", "/records"), fx.count("SELECT COUNT(*) FROM submissions"));
    assert_eq!(total("staff_jj", "/records"), of(&home), "本事业部的，含已调走设备的旧记录");
    assert_eq!(total("staff_zp", "/records"), of(&other), "调进来的设备不带来调拨前的记录");
}

/// 采集端设置的留痕：先按事业部筛再取最近 30 条，别的事业部改得再勤也挤不掉本事业部的。
#[test]
fn 采集端设置留痕_别的事业部改得勤_本事业部的仍看得到() {
    let Some(fx) = pg_fixture() else { return };
    let (mine, other) = (fx.device("101-01").division, fx.device("201-01").division);
    let mut client = fx.client();
    let mut log = |division: &str, text: &str| {
        client
            .execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('2026-12-01T08:00:00.000000+08:00', 't', $1, $2)", &[&crate::collector_settings::AUDIT_SWITCH, &format!("{division}：{text}")])
            .expect("留痕");
    };
    log(&mine, "本事业部改过一次");
    for n in 0..40 {
        log(&other, &format!("别处改第 {n} 次"));
    }
    let page = |user: &str| pg_visit(&fx, Some(user), "GET", "/collector-settings", None, None).1;
    let staff = page("staff_jj");
    assert!(staff.contains("本事业部改过一次") && !staff.contains("别处改第"), "事业部设备员只看、且看得到本事业部的");
    let admin = page("it_admin");
    assert!(admin.contains("别处改第 39 次") && !admin.contains("别处改第 9 次"), "全厂账号看最近 30 条");
}

/// 预编译语句缓存（ei-pg）：同一写法第二次才留；表结构变了自动清掉重试，不把错误带给业务。
#[test]
fn 预编译语句缓存_第二次才留_表结构变了照常取数() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let mut owner = fx.test_db.migrator_client();
    owner.batch_execute("CREATE TABLE fast_reads(n BIGINT); INSERT INTO fast_reads VALUES (7)").expect("建表");
    owner.batch_execute(&format!("GRANT SELECT ON fast_reads TO {}", fx.test_db.app_role)).expect("授权");
    let before = client.cached_statements();
    let sql = "SELECT * FROM fast_reads WHERE n>$1";
    assert_eq!(client.query(sql, &[&0i64]).expect("第一次").len(), 1);
    assert_eq!(client.cached_statements(), before, "只见过一次的不留");
    assert_eq!(client.query(sql, &[&0i64]).expect("第二次").len(), 1);
    assert_eq!(client.cached_statements(), before + 1);
    // 别的连接改了表结构：缓存的语句结果列对不上了
    owner.batch_execute("ALTER TABLE fast_reads ADD COLUMN extra TEXT DEFAULT '新列'").expect("改表");
    let row = client.query_one(sql, &[&0i64]).expect("改表后照常");
    assert_eq!((row.get::<_, i64>(0), row.get::<_, String>(1)), (7, "新列".to_string()));
    // 种数有上限，写法再多也不会一直涨
    for n in 0..postgres::CACHE_LIMIT + 50 {
        let one_off = format!("SELECT {n}::bigint");
        client.query_one(&one_off, &[]).expect("取数");
        client.query_one(&one_off, &[]).expect("取数");
    }
    assert!(client.cached_statements() <= postgres::CACHE_LIMIT, "{}", client.cached_statements());
}
