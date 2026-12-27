//! 工单 #82 验收测试：恢复之后，备份点之后到的摆渡包不管有几个，都要重放补回。
//!
//! 背景：恢复把任务表整张换回备份点的样子，数据库的统计信息跟着认为任务表只有一两行；原先的任务领取语句在这种状态下
//! 「要 1 个却把车道里待处理的全标成处理中」（见 `worker::queue::claim` 的说明），重放时只做了第一个包，
//! 其余重放任务停在处理中、要等租约到期才回收，恢复说明里报「…条没能补回…需人工处理」。
//! 领取本身的用例在 `worker/queue/tests.rs`（t82_ 开头的三条）；这里守的是恢复这条整链（业务规格 #15）。

use crate::backup::TRIGGER_MANUAL;
use crate::backup::pg::PgBackup;
use crate::main_side::PgMainSide;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use crate::{backup, restore};
use ei_core::calendar::{Shift, factory_now};
use ei_core::contract::Record;

/// 把一条记录单独打成一个摆渡包放进收件箱，跑一轮主系统后台（导入 + 照片处理）——与真实摆渡同一入口。
fn ferry_in_one_package(fx: &PgFixture, record: &Record) {
    let payload = serde_json::json!({ "records": [serde_json::to_value(record).expect("序列化")] });
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    fx.run_worker();
}

/// #15 / 工单 #82：备份点之后分三个摆渡包各到一条记录，恢复到备份点后三个包全部重放、三条记录全部补回；
/// 没有重放任务停在处理中（也没有待处理、失败的），每个重放任务只领了一次；恢复说明与恢复留痕里都没有「没能补回」。
#[test]
fn t82_恢复_备份点之后的三个摆渡包全部重放补回_没有停在处理中的重放任务() {
    // 备份点之后各自单独成包的设备（样例设备，各一条早班记录）
    const DEVICES_AFTER_BACKUP: [&str; 3] = ["101-01", "101-02", "101-03"];
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let today = now.date_naive();
    ferry_in_one_package(&fx, &pg_submission(&fx, &fx.device(DEVICES_AFTER_BACKUP[0]), "uuid-t82-before-backup-1", today, Shift::Night, now, &[]));
    let pg_config = fx.pg_config();
    let side = PgMainSide { config: &fx.config, pg: &pg_config };
    let backup = PgBackup { config: &fx.config, pg: &pg_config, side: &side };
    let point = backup.create_backup(TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(point.ok, "{}", point.summary);
    std::thread::sleep(std::time::Duration::from_millis(1100)); // 归档时刻确实晚于备份点开始时刻
    let after_backup: Vec<String> = DEVICES_AFTER_BACKUP.iter().enumerate().map(|(i, _)| format!("uuid-t82-after-backup-0{}", i + 1)).collect();
    for (code, uuid) in DEVICES_AFTER_BACKUP.iter().zip(&after_backup) {
        ferry_in_one_package(&fx, &pg_submission(&fx, &fx.device(code), uuid, today, Shift::Early, now, &[]));
    }
    let packages = DEVICES_AFTER_BACKUP.len();
    let all_count = (1 + packages) as i64;
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), all_count);

    let outcome = restore::pg::restore_backup(&backup, &point.backup_id, "测试管理员", None).expect("恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    assert_eq!(outcome.expected, packages, "对账基准：备份点之后入账的条数");
    assert_eq!(outcome.replay.candidates, packages, "备份点之后的包都是重放候选");
    assert_eq!(outcome.replay.imported, packages, "三个包都重放入账：{}", outcome.summary);
    assert!(outcome.missing.is_empty(), "全部补回：{:?}", outcome.missing);
    assert!(!outcome.summary.contains("没能补回"), "恢复说明：{}", outcome.summary);
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), all_count, "备份点 1 条 + 重放补回 3 条");
    let booked = crate::store::pg::list_total(&mut fx.client(), "submissions", None, None).expect("总条数账");
    assert_eq!(booked, all_count, "清单总条数的账跟着备份回来，装数时不重复记，重放补回的照常记上");
    for uuid in &after_backup {
        assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE submission_uuid='{uuid}'")), 1, "{uuid} 补回了");
    }
    // 重放任务：三个都做完了，各只领过一次；整张任务表没有停在处理中、待处理或失败的
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE subject LIKE '重放:%' AND state='done' AND attempts=1"), packages as i64);
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE state<>'done'"), 0, "没有停在处理中（或待处理、失败）的任务");
    // 恢复留痕（独立于主库的备份操作库）同样记「全部补回」
    let ops = backup::open_ops(&fx.config).expect("备份操作库");
    let (state, missing, detail): (String, i64, String) =
        ops.query_row("SELECT state, replay_missing, COALESCE(detail,'') FROM restore_log", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("留痕");
    assert_eq!((state.as_str(), missing), ("ok", 0));
    assert!(!detail.contains("没能补回"), "恢复留痕：{detail}");
}
