//! 防拼接 SQL 的源码检查（工单 #90）：交给数据库执行的 SQL 文本里，只许出现写死的文字、常量、数字和占位符；
//! 外面来的内容（页面参数、表单、摆渡包、数据库里读出来的字、文件、环境变量）一律走参数，拼进 SQL 文本就不通过。
//!
//! 查什么：采集端、主系统、公共库、程序入口四个包的全部正式代码（两端的 SQLite 与 PostgreSQL 都查）；测试代码与冒烟程序不查。
//! 怎么查：见 `analyzer.rs`。不是按字面找 `format!`，而是顺着变量、函数参数、结构体字段一路追到来源，
//! 所以拼列名常量、拼 `$1` 这类现有写法不用逐处登记，隔几层函数拼进来的外来内容也查得出。
//! 在哪跑：`cargo test --workspace`，不用数据库；公开仓的 CI 每轮都跑。
//!
//! 不通过时怎么办：把报出来的那个值改成占位符（PostgreSQL 用 `SqlArgs::push`，SQLite 用 `?`）。
//! 表名、列名没法用占位符，要么写死，要么从写死的清单里挑（`&'static str`）；实在要用运行时的名字，加引号的函数登记到 [`TRUSTED`]。
//!
//! 查不到的：安装与备份的 shell 脚本、数据库函数里的 `EXECUTE`。这几样改动时仍靠评审看。

mod analyzer;

use analyzer::{Finding, Report, analyze, production_sources};
use std::path::Path;

/// 结果当可靠处理的函数：（文件, 函数名, 理由）。每加一条都等于开一个口子，理由要写清它自己怎么保证安全；改这些函数时要重新评审。
const TRUSTED: &[(&str, &str, &str)] = &[
    ("crates/ei-main/src/backup/pg.rs", "quote_ident", "把名字整个放进双引号、里面的双引号写两遍，只会被当成一个表名或列名"),
    ("crates/ei-main/src/pg/grants.rs", "checked_role", "账号名只许小写字母、数字、下划线，别的直接报错"),
    ("crates/ei-main/src/restore/pg.rs", "plain_indexes", "索引名与建索引语句取自数据库系统目录（库刚按程序自带的迁移清单建好，不是备份文件里的内容），名字已由数据库加好引号（format %I）"),
    ("crates/ei-main/src/restore/pg.rs", "foreign_keys", "外键的表名与定义取自数据库系统目录，表名已由数据库加好引号（format %I）"),
];

/// 不查的正式代码文件：（文件, 理由）。
const SKIPPED: &[(&str, &str)] =
    &[("crates/ei-main/src/pg/testing.rs", "测试夹具：建随机名的临时库与账号，名字由它自己生成；放在正式目录里只为让各包的测试共用")];

/// 要查的包。冒烟程序 ei-smoke 是测试工具，不部署，不查。
const PACKAGES: &[&str] = &["ei-core", "ei-collector", "ei-main", "ei-app"];

/// 现有代码约有 730 处执行 SQL（旧 SQLite 版主系统删掉之后，工单 #74④）。查到的处数少于这个数，多半是检查程序自己认不出代码了，不能当作通过。
const EXPECTED_AT_LEAST: usize = 650;

/// 语法树是逐层往里走的，层数多，默认的 2 MB 测试线程栈不够。
const STACK_BYTES: usize = 256 * 1024 * 1024;

/// 换一个大栈的线程跑。
fn with_large_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(STACK_BYTES).spawn(work).expect("开线程").join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn listed(findings: &[&Finding]) -> String {
    findings.iter().map(|f| format!("  {}:{}（函数 {}）{}\n", f.place.file, f.place.line, f.place.function, f.message)).collect()
}

/// 故意写错的一小段，和正式代码放在一起查：用的是主系统真实的取数函数，外来内容隔了一层函数才拼进去。
/// 它没被查出来，说明检查程序跟不上现在的代码了，正式代码「没有问题」的结论也就不算数。
const PROBE_FILE: &str = "crates/ei-main/src/web/故意写错的例子.rs";
const PROBE: &str = r#"
fn probe_clause(column: &str, keyword: &str) -> String {
    format!(" AND {column} LIKE '%{keyword}%'")
}
fn probe_page(ctx: &Ctx<'_>, req: &Req) -> anyhow::Result<Vec<Value>> {
    let mut args = SqlArgs::new();
    let mut clause = scope_pg(ctx, "d.division", &mut args);
    clause.push_str(&probe_clause("d.name", req.q("q").unwrap_or_default()));
    query_json_pg(&mut *ctx.db()?, &format!("SELECT d.id FROM devices d WHERE 1=1{clause}"), &args)
}
"#;

#[test]
fn t90_正式代码的_sql_文本里没有外来内容() {
    let report: Report = with_large_stack(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("仓库根目录");
        let mut sources: Vec<(String, String)> = PACKAGES.iter().flat_map(|p| production_sources(&root, &root.join("crates").join(p).join("src"))).collect();
        for (skipped, _) in SKIPPED {
            assert!(sources.iter().any(|(file, _)| file == skipped), "不查的文件 {skipped} 已经不在了，请从清单里删掉");
        }
        sources.retain(|(file, _)| !SKIPPED.iter().any(|(skipped, _)| file == skipped));
        sources.push((PROBE_FILE.into(), PROBE.into()));
        let trusted: Vec<(&str, &str)> = TRUSTED.iter().map(|(file, name, _)| (*file, *name)).collect();
        analyze(&sources, &trusted)
    });
    let (probe, real): (Vec<&Finding>, Vec<&Finding>) = report.findings.iter().partition(|f| f.place.file == PROBE_FILE);
    assert!(
        real.is_empty(),
        "下面这些地方把不是写死的内容拼进了 SQL 文本。请改用占位符（PostgreSQL 用 SqlArgs::push，SQLite 用 ?），办法见本文件开头：\n{}",
        listed(&real)
    );
    assert!(probe.len() == 1 && probe[0].place.function == "probe_clause", "故意写错的例子没有查准，检查程序要跟着代码改：\n{}", listed(&probe));
    assert!(report.executed >= EXPECTED_AT_LEAST, "只查到 {} 处执行 SQL，比预期的 {EXPECTED_AT_LEAST} 少，检查程序可能认不出现在的写法了", report.executed);
    for (file, name, _) in TRUSTED {
        assert!(report.functions.contains(&(file.to_string(), name.to_string())), "例外清单里的 {file} {name} 已经不在了，请删掉这一条");
    }
}

/// 单独查一小段代码，返回报出来的函数名。
fn functions_reported(source: &str) -> Vec<String> {
    let source = source.to_string();
    let report = with_large_stack(move || analyze(&[("crates/demo/src/web/pages.rs".into(), source)], &[]));
    let mut names: Vec<String> = report.findings.into_iter().map(|f| f.place.function).collect();
    names.dedup();
    names
}

#[test]
fn t90_危险写法都查得出() {
    // （写法, 代码）；每段都应在函数 bad 里报出来
    let cases: &[(&str, &str)] = &[
        ("页面参数直接填进引号里", r#"fn bad(db: &Connection, req: &Req) { db.execute(&format!("DELETE FROM t WHERE name='{}'", req.q("name")), []); }"#),
        ("先存进变量再拼", r#"fn bad(db: &Connection, req: &Req) { let name = req.q("name"); let sql = format!("SELECT 1 FROM t WHERE name='{name}'"); db.query_row(&sql, [], |r| r.get(0)); }"#),
        ("用加号接", r#"fn bad(db: &Connection, req: &Req) { db.prepare(&("SELECT 1 FROM t WHERE name=".to_string() + req.q("name"))); }"#),
        ("push_str 追加", r#"fn bad(db: &Connection, req: &Req) { let mut sql = "SELECT 1 FROM t".to_string(); if req.on() { sql.push_str(req.q("where")); } db.prepare(&sql); }"#),
        ("write! 追加", r#"fn bad(db: &Connection, req: &Req) { let mut sql = String::new(); write!(sql, "SELECT 1 FROM t WHERE a={}", req.q("a")); db.prepare(&sql); }"#),
        ("交给别的函数去追加", r#"fn add(sql: &mut String, text: &str) { sql.push_str(text); } fn bad(db: &Connection, req: &Req) { let mut sql = String::new(); add(&mut sql, req.q("a")); db.prepare(&sql); }"#),
        ("+= 追加", r#"fn bad(db: &Connection, req: &Req) { let mut sql = String::from("SELECT 1"); sql += req.q("tail"); db.execute_batch(&sql); }"#),
        ("排序列名由页面指定", r#"fn bad(db: &mut Client, req: &Req) { let order = req.q("sort"); db.query(&format!("SELECT * FROM t ORDER BY {order}"), &[]); }"#),
        ("IN 列表用逗号接起来", r#"fn bad(db: &mut Client, names: &Names) { let list = names.read().join("','"); db.query(&format!("SELECT 1 FROM t WHERE a IN ('{list}')"), &[]); }"#),
        ("自己给单引号转义", r#"fn bad(db: &mut Client, req: &Req) { let safe = req.q("a").replace("'", "''"); db.batch_execute(&format!("DELETE FROM t WHERE a='{safe}'")); }"#),
        ("库里读出来的内容又拼进 SQL", r#"fn bad(db: &mut Client) { let name: String = db.query_one("SELECT name FROM t", &[]).get(0); db.batch_execute(&format!("DROP TABLE {name}")); }"#),
        ("环境变量拼进 SQL", r#"fn bad(db: &mut Client) { let role = std::env::var("ROLE").unwrap(); db.batch_execute(&format!("GRANT SELECT ON t TO {role}")); }"#),
        ("整句 SQL 由外面给", r#"fn bad(db: &mut Client, req: &Req) { db.simple_query(req.q("sql")); }"#),
        ("只有一个分支不对", r#"fn bad(db: &Connection, req: &Req) { let tail = match req.kind() { 1 => "", 2 => " AND a=1", _ => req.q("tail") }; db.prepare(&format!("SELECT 1 FROM t WHERE 1=1{tail}")); }"#),
        ("循环里后改的变量", r#"fn bad(db: &Connection, req: &Req) { let mut tail = String::new(); for name in req.names() { db.prepare(&format!("SELECT 1 FROM t {tail}")); tail = name; } }"#),
        ("在事务的回调里执行", r#"fn bad(db: &mut Client, req: &Req) { write_tx(db, "写", |tx| { tx.execute(&format!("UPDATE t SET a='{}'", req.q("a")), &[]) }); }"#),
        ("回调收到的参数", r#"fn bad(db: &Connection, req: &Req) { req.names().iter().for_each(|name| { db.execute(&format!("DELETE FROM t WHERE a='{name}'"), []); }); }"#),
        ("COPY 的表名", r#"fn bad(db: &mut Transaction, req: &Req) { db.copy_in(&format!("COPY {} FROM STDIN", req.q("table"))); }"#),
        ("写成 类型::方法", r#"fn bad(db: &Connection, req: &Req) { Connection::execute(db, &format!("DELETE FROM {}", req.q("t")), []); }"#),
        ("自己的结构体转成文字", r#"struct Scope { text: String } fn bad(db: &Connection, scope: &Scope) { db.prepare(&format!("SELECT 1 FROM t {scope}")); }"#),
        ("宏里执行", r#"fn bad(db: &Connection) { select! { x = db.query(sql) => { } } }"#),
        ("别处没人调用的函数收 SQL", r#"fn bad(db: &Connection, sql: &str) { db.prepare(sql); }"#),
    ];
    for (title, code) in cases {
        assert_eq!(functions_reported(code), ["bad"], "没查出来：{title}");
    }
}

#[test]
fn t90_隔着函数和结构体也能追到拼接的地方() {
    // 报在 clause（拼接处），不是报在执行的 run 或传参的 page
    let through_functions = r#"
        fn run(db: &Connection, sql: &str) { db.prepare(sql); }
        fn clause(column: &str, value: &str) -> String { format!(" AND {column}='{value}'") }
        fn page(db: &Connection, req: &Req) { run(db, &format!("SELECT 1 FROM t WHERE 1=1{}", clause("name", req.q("name")))); }
    "#;
    assert_eq!(functions_reported(through_functions), ["clause"]);
    // 同样的 clause，传进来的都是写死的，就不报
    assert!(functions_reported(&through_functions.replace(r#"req.q("name")"#, r#""固定值""#)).is_empty());

    let through_fields = r#"
        struct Columns { division: String }
        fn list(db: &Connection, columns: &Columns) { db.prepare(&format!("SELECT {} FROM t", columns.division)); }
        fn page(db: &Connection, req: &Req) { list(db, &Columns { division: req.q("column").to_string() }); }
    "#;
    assert_eq!(functions_reported(through_fields), ["list"]);
    assert!(functions_reported(&through_fields.replace(r#"req.q("column").to_string()"#, r#""d.division".to_string()"#)).is_empty());

    // 能从 JSON 直接读出来的结构体：字段内容是外面定的
    let from_json = r#"
        #[derive(Deserialize)] struct Table { name: String }
        fn dump(db: &mut Client, table: &Table) { db.batch_execute(&format!("DROP TABLE {}", table.name)); }
        fn page(db: &mut Client) { dump(db, &read()); }
    "#;
    assert_eq!(functions_reported(from_json), ["dump"]);
}

#[test]
fn t90_现行的安全写法不误报() {
    let code = r#"
        const COLUMNS: &str = "id, name";
        struct SqlArgs { values: Vec<Box<dyn ToSql>> }
        impl SqlArgs {
            fn new() -> SqlArgs { SqlArgs { values: Vec::new() } }
            fn push(&mut self, value: impl ToSql) -> String { self.values.push(Box::new(value)); format!("${}", self.values.len()) }
            fn as_params(&self) -> Vec<&dyn ToSql> { self.values.iter().collect() }
        }
        struct Area { column: &'static str }
        struct Page { size: i64, number: i64 }
        impl Page { fn sql(&self) -> String { format!(" LIMIT {} OFFSET {}", self.size, (self.number - 1) * self.size) } }
        fn order(kind: &str) -> &'static str { match kind { "name" => "name", _ => "id" } }

        fn literal(db: &Connection, req: &Req) { db.execute("DELETE FROM t WHERE name=?", params![req.q("name")]); }
        fn placeholders(db: &mut Client, req: &Req) {
            let mut args = SqlArgs::new();
            let mut sql = format!("SELECT {COLUMNS} FROM t WHERE name={}", args.push(req.q("name").to_string()));
            if let Some(team) = req.q("team") { let mark = args.push(team); sql.push_str(&format!(" AND team={mark}")); }
            db.query(&sql, &args.as_params());
        }
        fn question_marks(db: &Connection, req: &Req) {
            let names = req.names();
            let marks = vec!["?"; names.len()].join(",");
            db.prepare(&format!("SELECT 1 FROM t WHERE name IN ({marks})")).query_map(params_from_iter(names.iter()), |r| r.get(0));
        }
        fn fixed_choice(db: &mut Client, req: &Req, area: &Area, page: &Page) {
            db.query(&format!("SELECT {} FROM t ORDER BY {}{}", area.column, order(req.q("sort")), page.sql()), &[]);
        }
        fn fixed_tables(db: &mut Client, id: i64) { for (table, key) in [("a", "id"), ("b", "a_id")] { db.execute(&format!("DELETE FROM {table} WHERE {key} = {id}"), &[]); } }
        fn prepared(db: &Connection, req: &Req) { let mut statement = db.prepare("UPDATE t SET a=? WHERE id=?"); for name in req.names() { statement.execute(name); } }
    "#;
    assert_eq!(functions_reported(code), Vec::<String>::new());
}
