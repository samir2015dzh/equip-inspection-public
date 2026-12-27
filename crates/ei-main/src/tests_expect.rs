//! 测试支撑（工单 #74④）：把「写在用例里的期望值」与库里取出来的行逐行比对。
//!
//! 来历：原先许多用例是「同一份数据，旧 SQLite 版与现行 PostgreSQL 版各算一遍，结果相同」的对拍。旧版删除前，
//! 把当时两版相同的结果逐行固化成了期望值写进用例（#74④），以后现行版改了口径，用例会指出是哪张表、哪一行变了。
//!
//! 用例里的日期多数是「今天往前几天」，期望行里不能写死，用占位符：
//!   - `{D-5}`、`{D}`、`{D+1}`：今天往前 5 天、今天、明天的日期（`2026-12-19` 这种写法）；
//!   - `{月日 D-5}`：同一天的「月-日」（`12-19`，通知正文里用）；
//!   - `{分区 D-5}`：那一天的点检记录的照片所在分区（`2026-12`：分区按点检月分，用点检月截止日所在的年月命名）；
//!   - `{点检月 D-5}`：那一天所在点检月的标签（`2026-11-21 ~ 2026-12-20`，点检月 21 日至次月 20 日，业务规格 第 1 条）；
//!   - 用例自己登记的（包文件名、此刻算出来的时刻等），见 [`Placeholders::with`]。
//!
//! 「封账后才有」的行（期后调整等）随运行当天的日期而有无：点检月在次月 21 日 06:00 封账（业务规格 第 7 条），
//! 用例用 [`sealed`] 判断那一天所在的点检月此刻封没封账，再决定期望里有没有这一行。

use chrono::{Datelike, Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, inspection_month_of};
use postgres::Client;
use std::collections::BTreeMap;

/// 取出来的行：每列都转成文本，行与行之间排好序（比对与先后无关）。
pub(crate) type Rows = Vec<Vec<String>>;

/// 执行一条各列都是文本的查询，行排好序返回。
pub(crate) fn text_rows(client: &mut Client, sql: &str) -> Rows {
    let mut rows: Rows =
        client.query(sql, &[]).unwrap_or_else(|e| panic!("{sql}：{e}")).iter().map(|row| (0..row.len()).map(|i| row.get::<_, String>(i)).collect()).collect();
    rows.sort();
    rows
}

/// 这一天所在的点检月此刻是否已封账：封账时刻是点检月结束后第二天（21 日）的 06:00，只看时刻（业务规格 第 7 条）。
pub(crate) fn sealed(day: NaiveDate, now: &FactoryTime) -> bool {
    /// 封账在点检月最后一天的次日几点
    const SEAL_HOUR: u32 = 6;
    let seal_day = inspection_month_of(day).last_day + Duration::days(1);
    now.naive_local() >= seal_day.and_hms_opt(SEAL_HOUR, 0, 0).expect("合法时刻")
}

/// 期望值里的占位符表。
pub(crate) struct Placeholders {
    today: NaiveDate,
    custom: Vec<(String, String)>,
}

impl Placeholders {
    /// `today`：用例里的「今天」（各个「往前几天」的基准日）。
    pub(crate) fn new(today: NaiveDate) -> Placeholders {
        Placeholders { today, custom: Vec::new() }
    }

    /// 登记一个用例自己的占位符：期望行里写 `{name}`，比对时换成 `value`。
    pub(crate) fn with(mut self, name: &str, value: impl Into<String>) -> Placeholders {
        self.custom.push((format!("{{{name}}}"), value.into()));
        self
    }

    /// 登记一个摆渡包：`{name}` 是包文件名，`{name}号` 是包号（文件名最后一段，不带扩展名）。
    pub(crate) fn with_package(self, name: &str, filename: &str) -> Placeholders {
        let package_id = filename.rsplit('_').next().unwrap_or_default().trim_end_matches(".pkg").to_string();
        self.with(&format!("{name}号"), package_id).with(name, filename)
    }

    /// 占位符里的日期：`D`、`D-5`、`D+1`。
    fn day(&self, token: &str) -> Option<NaiveDate> {
        let offset = token.strip_prefix('D')?;
        if offset.is_empty() {
            return Some(self.today);
        }
        Some(self.today + Duration::days(offset.parse::<i64>().ok()?))
    }

    /// 一个占位符（不带花括号）换成实际文字；认不出的返回 None。
    fn value(&self, token: &str) -> Option<String> {
        if let Some(day) = token.strip_prefix("月日 ") {
            return Some(self.day(day)?.format("%m-%d").to_string());
        }
        if let Some(day) = token.strip_prefix("分区 ") {
            let cutoff = inspection_month_of(self.day(day)?).last_day;
            return Some(format!("{:04}-{:02}", cutoff.year(), cutoff.month()));
        }
        if let Some(day) = token.strip_prefix("点检月 ") {
            return Some(inspection_month_of(self.day(day)?).label());
        }
        self.day(token).map(|day| day.to_string())
    }

    /// 把一段期望文字里的占位符全换成实际值。
    pub(crate) fn render(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (name, value) in &self.custom {
            text = text.replace(name, value);
        }
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            // 占位符不跨行、里面不再有花括号；别的花括号（比如结构体打印出来的）原样留着
            let token = rest[start + 1..].find(['{', '}', '\n']).filter(|end| rest[start + 1..][*end..].starts_with('}')).map(|end| &rest[start + 1..start + 1 + end]);
            match token.and_then(|token| self.value(token).map(|value| (token, value))) {
                Some((token, value)) => {
                    out.push_str(&value);
                    rest = &rest[start + token.len() + 2..];
                }
                None => {
                    out.push('{');
                    rest = &rest[start + 1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// 把期望行里的占位符换成实际值并排好序。
    pub(crate) fn rows(&self, expected: &Rows) -> Rows {
        let mut rows: Rows = expected.iter().map(|row| row.iter().map(|cell| self.render(cell)).collect()).collect();
        rows.sort();
        rows
    }

    /// 核对一条查询取出来的行与写在用例里的期望行完全相同（不分先后）。
    pub(crate) fn assert_rows(&self, client: &mut Client, label: &str, sql: &str, expected: &[&[&str]]) {
        assert_same_rows(label, &text_rows(client, sql), &self.rows(&owned(expected)));
    }

    /// 核对用例里算出来的一组行（不是直接查库得来的）与写在用例里的期望行完全相同（不分先后）。
    pub(crate) fn assert_given(&self, label: &str, actual: &Rows, expected: &[&[&str]]) {
        let mut actual = actual.clone();
        actual.sort();
        assert_same_rows(label, &actual, &self.rows(&owned(expected)));
    }

    /// 核对一个结果按 JSON 输出的样子（页面与只读 API 给出去的就是这个）与写在用例里的 JSON 完全相同。
    /// `expected` 是 JSON 文字，其中可以用占位符；字段先后、空白不计。
    pub(crate) fn assert_json(&self, label: &str, actual: &impl serde::Serialize, expected: &str) {
        let actual = serde_json::to_value(actual).expect("结果能输出成 JSON");
        let rendered = self.render(expected);
        let expected: serde_json::Value = serde_json::from_str(&rendered).unwrap_or_else(|e| panic!("{label}：期望值不是合法的 JSON（{e}）：\n{rendered}"));
        assert!(
            actual == expected,
            "{label} 与期望不符\n  实际：{}\n  期望：{}",
            serde_json::to_string_pretty(&actual).unwrap_or_default(),
            serde_json::to_string_pretty(&expected).unwrap_or_default()
        );
    }

    /// 核对一个算出来的结果（结构体、列表等）逐字段与期望相同。`expected` 是把期望结果按 `{:#?}` 的样子写出来的文字
    /// （字段名: 值，一行一个；整体缩进多少不计），其中可以用占位符。不同时指出第一处不同在哪一行。
    pub(crate) fn assert_value(&self, label: &str, actual: &impl std::fmt::Debug, expected: &str) {
        let actual = format!("{actual:#?}");
        let expected = self.render(&dedent(expected));
        if actual.trim() != expected.trim() {
            let differing = actual.trim().lines().zip(expected.trim().lines()).position(|(a, e)| a != e);
            let (a, e) = match differing {
                Some(line) => (actual.trim().lines().nth(line).unwrap_or_default(), expected.trim().lines().nth(line).unwrap_or_default()),
                None => ("（行数不同）", "（行数不同）"),
            };
            panic!("{label} 与期望不符\n  第一处不同：实际「{a}」，期望「{e}」\n实际：\n{actual}\n期望：\n{expected}");
        }
    }
}

/// 去掉每行共有的缩进（期望值写在用例里时跟着代码缩进）。
fn dedent(text: &str) -> String {
    let indent = text.lines().filter(|line| !line.trim().is_empty()).map(|line| line.len() - line.trim_start().len()).min().unwrap_or(0);
    text.lines().map(|line| if line.len() >= indent { &line[indent..] } else { line.trim_start() }).collect::<Vec<_>>().join("\n")
}

/// 写在用例里的期望行（字面量）转成可拼接的行。
pub(crate) fn owned(rows: &[&[&str]]) -> Rows {
    rows.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect()
}

/// 两组排好序的行必须完全相同；不同时指出哪几行多、哪几行少。
pub(crate) fn assert_same_rows(label: &str, actual: &Rows, expected: &Rows) {
    if actual != expected {
        let extra: Vec<_> = actual.iter().filter(|row| !expected.contains(row)).collect();
        let missing: Vec<_> = expected.iter().filter(|row| !actual.contains(row)).collect();
        panic!("{label} 与期望不符（库里 {} 行，期望 {} 行）\n  库里多出（或与期望不同）的行：{extra:#?}\n  期望有、库里没有的行：{missing:#?}", actual.len(), expected.len());
    }
}

/// 一张表在这一步之后的变化：多了哪几行、少了哪几行（行里各列的含义见取数的查询）。
pub(crate) struct Change {
    pub(crate) table: &'static str,
    pub(crate) added: Rows,
    pub(crate) removed: Rows,
}

/// 这张表多了这几行。
pub(crate) fn added(table: &'static str, rows: &[&[&str]]) -> Change {
    Change { table, added: owned(rows), removed: Vec::new() }
}

/// 这张表有的行变了：`removed` 是变之前的样子，`added` 是变之后的样子（纯新增的行也放在 `added` 里）。
pub(crate) fn changed(table: &'static str, removed: &[&[&str]], added: &[&[&str]]) -> Change {
    Change { table, added: owned(added), removed: owned(removed) }
}

impl Change {
    /// 条件成立时这张表还多这几行（「封账后才有」之类随日期有无的行）。
    pub(crate) fn plus_if(mut self, condition: bool, rows: &[&[&str]]) -> Change {
        if condition {
            self.added.extend(owned(rows));
        }
        self
    }

    /// 这张表还多这几行（用例里拼出来的行，比如一条记录的整套明细）。
    pub(crate) fn plus(mut self, rows: Rows) -> Change {
        self.added.extend(rows);
        self
    }
}

/// 分步比对：一组查询（每张表一条），每做完一步核对一次「相对上一步，哪张表多了哪几行、少了哪几行」，
/// 没列出来的表必须原样不动。第一步相对的是空表。
/// 除了查库得来的表，还可以带「用例自己每步给出来的行」（比如盘上文件在不在），见 [`Steps::check_with`]。
pub(crate) struct Steps {
    queries: Vec<(&'static str, String)>,
    before: BTreeMap<&'static str, Rows>,
}

impl Steps {
    /// `queries`：（表名, 各列都是文本的查询）。
    pub(crate) fn new(queries: Vec<(&'static str, String)>) -> Steps {
        Steps { queries, before: BTreeMap::new() }
    }

    /// 核对这一步之后各表的变化。`changes` 里没提到的表不许变。
    pub(crate) fn check(&mut self, client: &mut Client, label: &str, placeholders: &Placeholders, changes: &[Change]) {
        self.check_with(client, label, placeholders, Vec::new(), changes);
    }

    /// 同 [`Steps::check`]，另带几张不是查库得来的「表」：`given` 是（表名, 这一步之后的全部行），同样按增减核对。
    pub(crate) fn check_with(&mut self, client: &mut Client, label: &str, placeholders: &Placeholders, given: Vec<(&'static str, Rows)>, changes: &[Change]) {
        let mut tables: Vec<(&'static str, Rows)> = self.queries.iter().map(|(table, sql)| (*table, text_rows(client, sql))).collect();
        for (table, mut rows) in given {
            rows.sort();
            tables.push((table, rows));
        }
        for change in changes {
            assert!(tables.iter().any(|(table, _)| *table == change.table), "{label}：没有「{}」这张表", change.table);
        }
        for (table, now) in tables {
            let mut expected = self.before.get(table).cloned().unwrap_or_default();
            for change in changes.iter().filter(|change| change.table == table) {
                for row in placeholders.rows(&change.removed) {
                    let position = expected.iter().position(|old| *old == row).unwrap_or_else(|| panic!("{label}：{table} 上一步里没有这一行，谈不上少掉：{row:?}"));
                    expected.remove(position);
                }
                expected.extend(placeholders.rows(&change.added));
            }
            expected.sort();
            assert_same_rows(&format!("{label}：{table}"), &now, &expected);
            self.before.insert(table, now);
        }
    }
}

#[test]
fn 占位符换成实际日期_分区_点检月() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 24).expect("日期");
    let placeholders = Placeholders::new(today).with("包1", "a.pkg");
    assert_eq!(placeholders.render("{D-5}T09:00 {D} {D+1} {月日 D-5} {分区 D-5} {点检月 D-5} {包1} {不认识}"), "2026-12-19T09:00 2026-12-24 2026-12-25 12-19 2026-12 2026-11-21 ~ 2026-12-20 a.pkg {不认识}");
    assert_eq!(placeholders.render("{分区 D}"), "2027-01", "12-24 属于 12-21 起的点检月，分区按截止日所在的 2027-01 命名");
    let at = |day: u32, hour: u32| {
        use chrono::TimeZone;
        ei_core::calendar::factory_offset().with_ymd_and_hms(2026, 12, day, hour, 0, 0).single().expect("时刻")
    };
    let in_november_month = NaiveDate::from_ymd_opt(2026, 12, 19).expect("日期");
    assert!(!sealed(in_november_month, &at(21, 5)), "21 日 06:00 前还没封账");
    assert!(sealed(in_november_month, &at(21, 6)), "21 日 06:00 起封账");
    assert!(!sealed(NaiveDate::from_ymd_opt(2026, 12, 21).expect("日期"), &at(24, 12)), "当月没封账");
    // 结构体打印出来自带花括号，不能把占位符吞掉
    assert_eq!(placeholders.render("Row {\n    day: \"{D-5}\",\n    list: {},\n}"), "Row {\n    day: \"2026-12-19\",\n    list: {},\n}");
    placeholders.assert_value("带缩进的期望", &vec![("甲", today - Duration::days(5))], "
        [
            (
                \"甲\",
                {D-5},
            ),
        ]");
}
