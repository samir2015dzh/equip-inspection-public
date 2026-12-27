//! 报表车道框架的用例：登记去重、排队位次、做完落文件、拒做不重试、临时失败重试与到上限后可重新登记、
//! 租约失效时结果不入库且文件不留、到期清理、后台进程分派到报表车道。

use super::*;
use crate::pg::testing::TestDb;
use crate::report_jobs::{TASK_REPORT_LABEL_PDF, TASK_REPORT_MATRIX};
use crate::worker::queue::{Executor, Handler, LeaseKeeper, process_available};
use serde_json::json;

fn config(dir: &tempfile::TempDir) -> MainConfig {
    MainConfig {
        data_dir: dir.path().join("main"),
        ferry_inbox: dir.path().join("bus/inbox"),
        config_outbox: dir.path().join("bus/outbox"),
        passphrase: "测试口令".into(),
        bind: "127.0.0.1:0".into(),
        gateway_secret: "s".into(),
        collector_public_url: String::new(),
        logout_url: String::new(),
    }
}

fn register(client: &mut Client, kind: &str, params: &Value, who: &str) -> Enqueued {
    crate::pg::write_tx(client, "登记报表任务", |tx| enqueue_job(tx, kind, params, who, "测试导出")).unwrap()
}

fn status(client: &mut Client, task_id: i64) -> JobStatus {
    job_status(client, task_id).unwrap().expect("有这件")
}

/// 用给定的处理函数把报表车道跑到空。
fn drain(config: &MainConfig, client: &mut Client, make: impl Fn() -> Box<dyn FnOnce(&MainConfig, &mut Client, &mut JobContext) -> anyhow::Result<JobOutput>>) {
    let executor = Executor::new(&REPORT_LANE, 0);
    let handler = |c: &mut Client, task: &Task, e: &Executor| run_with(config, c, task, e, make());
    let handler: Handler<'_> = &handler;
    process_available(client, &REPORT_LANE, &executor, &LeaseKeeper::new(), handler, None).unwrap();
}

#[test]
fn 同一人同一参数没做完时再登记_返回原任务_换人或换参数另登记_参数键顺序无关() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let first = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11", "division": "一事业部"}), "zhang");
    assert!(!first.existing);
    let again = register(&mut client, TASK_REPORT_MATRIX, &json!({"division": "一事业部", "month": "2026-11"}), "zhang");
    assert_eq!(again, Enqueued { task_id: first.task_id, existing: true });
    assert!(!register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11", "division": "一事业部"}), "li").existing);
    assert!(!register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-10", "division": "一事业部"}), "zhang").existing);
    assert!(!register(&mut client, TASK_REPORT_LABEL_PDF, &json!({"month": "2026-11", "division": "一事业部"}), "zhang").existing);
    let error = crate::pg::write_tx(&mut client, "登记", |tx| enqueue_job(tx, "import_package", &json!({}), "zhang", "x")).unwrap_err();
    assert!(format!("{error:#}").contains("报表车道没有"), "{error:#}");
    // 排队位次：同车道待处理里排在它前面的个数
    let statuses = jobs_of(&mut client, "zhang", 10).unwrap();
    assert_eq!(statuses.len(), 3);
    assert_eq!(statuses.last().unwrap().state, JobState::Queued { ahead: 0 });
    assert_eq!(statuses[0].state, JobState::Queued { ahead: 3 }, "zhang 的第三件前面还有 zhang 两件、li 一件");
}

#[test]
fn 做完_结果文件挪到正式位置_进度与一句话结果可查_暂存目录清掉() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let job = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang");
    drain(&config, &mut client, || {
        Box::new(|_config: &MainConfig, client: &mut Client, job: &mut JobContext| {
            assert_eq!(job.params()["month"], "2026-11");
            assert_eq!(job.requested_by(), "zhang");
            job.progress(client, 1, 3, "读数")?;
            let staged = job.staging_dir().join("x.xlsx");
            std::fs::write(&staged, b"workbook")?;
            job.progress(client, 3, 3, "写工作簿")?;
            Ok(JobOutput::with_file("导出 3 台", "../2026-11 点检矩阵.xlsx", "application/vnd.ms-excel", staged))
        })
    });
    let done = status(&mut client, job.task_id);
    assert_eq!(done.state, JobState::Done);
    assert_eq!((done.progress_done, done.progress_total, done.progress_note.as_str()), (3, 3, "写工作簿"));
    assert_eq!(done.summary.as_deref(), Some("导出 3 台"));
    assert_eq!(done.file_name.as_deref(), Some("2026-11 点检矩阵.xlsx"), "去掉路径分隔符与开头的点");
    assert_eq!(done.file_size, Some(8));
    let path = result_file(&config, &done).expect("有文件");
    assert_eq!(std::fs::read(&path).unwrap(), b"workbook");
    assert!(path.starts_with(jobs_dir(&config).join(job.task_id.to_string())));
    let staging_left = std::fs::read_dir(jobs_dir(&config).join(".staging")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(staging_left, 0, "暂存目录清掉");
    let task_state: String = client.query_one("SELECT state FROM task_queue WHERE id=$1", &[&job.task_id]).unwrap().get(0);
    assert_eq!(task_state, "done");
    // 做完后同参数再登记是新任务
    assert!(!register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang").existing);
}

#[test]
fn 做不了_不重试_原因可查() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let job = register(&mut client, TASK_REPORT_LABEL_PDF, &json!({"devices": []}), "zhang");
    drain(&config, &mut client, || Box::new(|_: &MainConfig, _: &mut Client, _: &mut JobContext| Err(JobRefused::new("没有选设备").into())));
    let refused = status(&mut client, job.task_id);
    assert_eq!(refused.state, JobState::Refused { reason: "没有选设备".into() });
    assert!(result_file(&config, &refused).is_none());
    let (state, attempts): (String, i64) =
        client.query_one("SELECT state, attempts FROM task_queue WHERE id=$1", &[&job.task_id]).map(|r| (r.get(0), r.get(1))).unwrap();
    assert_eq!((state.as_str(), attempts), ("done", 1), "拒做算了结，不重试");
}

#[test]
fn 临时失败按队列口径重试_到上限后显示失败_同参数可重新登记() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let params = json!({"month": "2026-11"});
    let job = register(&mut client, TASK_REPORT_MATRIX, &params, "zhang");
    drain(&config, &mut client, || {
        Box::new(|_: &MainConfig, _: &mut Client, job: &mut JobContext| {
            std::fs::write(job.staging_dir().join("half.xlsx"), b"half")?;
            anyhow::bail!("库忙")
        })
    });
    match status(&mut client, job.task_id).state {
        JobState::Retrying { last_error } => assert!(last_error.contains("库忙"), "{last_error}"),
        other => panic!("应等重试：{other:?}"),
    }
    assert!(register(&mut client, TASK_REPORT_MATRIX, &params, "zhang").existing, "等重试期间再点一次还是原任务");
    // 重试到上限（队列把它转 failed）
    client.execute("UPDATE task_queue SET state='failed', last_error='库忙' WHERE id=$1", &[&job.task_id]).unwrap();
    assert_eq!(status(&mut client, job.task_id).state, JobState::Failed { last_error: "库忙".into() });
    let again = register(&mut client, TASK_REPORT_MATRIX, &params, "zhang");
    assert!(!again.existing, "原任务失败到上限后，同参数可以重新登记");
    assert_eq!(status(&mut client, job.task_id).state, JobState::Refused { reason: "失败：库忙".into() });
    let staging_left = std::fs::read_dir(jobs_dir(&config).join(".staging")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(staging_left, 0, "失败时暂存目录也清掉");
}

#[test]
fn 租约失效后做完的结果不入库_挪好的文件删掉() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let job = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang");
    let mut other = db.app_client();
    let executor = Executor::new(&REPORT_LANE, 0);
    let task = crate::worker::queue::claim_next(&mut client, &REPORT_LANE, &executor).unwrap().unwrap();
    let outcome = run_with(&config, &mut client, &task, &executor, |_, _, job| {
        let staged = job.staging_dir().join("x.pdf");
        std::fs::write(&staged, b"pdf")?;
        // 处理途中租约被判过期、被别的执行者接手
        other.execute("UPDATE task_queue SET claimed_by='别人' WHERE id=$1", &[&job.task_id()])?;
        Ok(JobOutput::with_file("做完", "x.pdf", "application/pdf", staged))
    });
    let error = outcome.unwrap_err();
    assert!(error.chain().any(|c| c.downcast_ref::<crate::worker::queue::LeaseLost>().is_some()), "{error:#}");
    let left = status(&mut client, job.task_id);
    assert!(left.finished_at.is_none(), "结果不入库");
    assert!(!jobs_dir(&config).join(job.task_id.to_string()).exists(), "挪好的文件删掉");
}

#[test]
fn 到期清理_删登记行与文件_补删孤儿目录_排队中的不动() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let old = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-10"}), "zhang");
    drain(&config, &mut client, || {
        Box::new(|_: &MainConfig, _: &mut Client, job: &mut JobContext| {
            let staged = job.staging_dir().join("x.xlsx");
            std::fs::write(&staged, b"x")?;
            Ok(JobOutput::with_file("好", "x.xlsx", "application/vnd.ms-excel", staged))
        })
    });
    let waiting = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang");
    client
        .execute("UPDATE report_jobs SET finished_at='2000-01-01T00:00:00.000Z', requested_at='2000-01-01T00:00:00.000Z' WHERE task_id=$1", &[&old.task_id])
        .unwrap();
    client.execute("UPDATE report_jobs SET requested_at='2000-01-01T00:00:00.000Z' WHERE task_id=$1", &[&waiting.task_id]).unwrap();
    let orphan = jobs_dir(&config).join("999999");
    std::fs::create_dir_all(&orphan).unwrap();
    assert_eq!(purge_expired(&config, &mut client).unwrap(), 1);
    assert!(job_status(&mut client, old.task_id).unwrap().is_none());
    assert!(!jobs_dir(&config).join(old.task_id.to_string()).exists());
    assert!(!orphan.exists(), "孤儿目录补删");
    assert_eq!(status(&mut client, waiting.task_id).state, JobState::Queued { ahead: 0 }, "还在排队的不清");
}

#[test]
fn 后台进程把报表任务分派到报表车道_参数不全的拒做不重试() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let mut client = db.app_client();
    let job = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang");
    let executor = Executor::new(&REPORT_LANE, 0);
    let processed = crate::worker::pg::lane_round(&config, &mut client, &REPORT_LANE, &executor, &LeaseKeeper::new(), false, None).unwrap();
    assert_eq!(processed, 1);
    // 导入、照片车道领不到它
    let import = Executor::new(&crate::worker::IMPORT_LANE, 0);
    assert!(crate::worker::queue::claim_next(&mut client, &crate::worker::IMPORT_LANE, &import).unwrap().is_none());
    // 处理已由 #43 接上（report_jobs::handlers）：参数缺设备是业务上做不了，记拒做、不重试
    match status(&mut client, job.task_id).state {
        JobState::Refused { reason } => assert!(reason.contains("device_id"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// 租约过期、接手的执行者已经交付之后，原执行者才做完：它的结果作废，但不能动接手者交付的文件（工单 #99）。
#[test]
fn 过期执行者晚到_不删接手者已交付的结果() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let (mut client, mut other) = (db.app_client(), db.app_client());
    let job = register(&mut client, TASK_REPORT_MATRIX, &json!({"month": "2026-11"}), "zhang");
    let (slow, fast) = (Executor::new(&REPORT_LANE, 0), Executor::new(&REPORT_LANE, 1));
    let task = crate::worker::queue::claim_next(&mut client, &REPORT_LANE, &slow).unwrap().unwrap();
    let deliver = |job: &mut JobContext, data: &[u8]| {
        let staged = job.staging_dir().join("x.xlsx");
        std::fs::write(&staged, data)?;
        Ok(JobOutput::with_file("做完", "x.xlsx", "application/x", staged))
    };
    let outcome = run_with(&config, &mut client, &task, &slow, |config, _, job| {
        other.execute("UPDATE task_queue SET lease_until='2000-01-01T00:00:00.000Z' WHERE id=$1", &[&job.task_id()])?;
        crate::worker::queue::reclaim_expired(&mut other, &REPORT_LANE)?;
        other.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE id=$1", &[&job.task_id()])?;
        let again = crate::worker::queue::claim_next(&mut other, &REPORT_LANE, &fast)?.expect("接手");
        run_with(config, &mut other, &again, &fast, |_, _, job| deliver(job, b"second"))?;
        deliver(job, b"first")
    });
    assert!(outcome.is_err(), "晚到的不算数");
    let done = status(&mut client, job.task_id);
    let path = result_file(&config, &done).expect("接手者交付的还在");
    assert_eq!(std::fs::read(path).unwrap(), b"second");
}
