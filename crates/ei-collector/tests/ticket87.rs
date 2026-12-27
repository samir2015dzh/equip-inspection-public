//! 工单 #87 ⑩ 验收：采集端服务还在跑时手工恢复要被拒绝、库不动；停了才能恢复；恢复期间服务起不来。

use ei_collector::{CollectorConfig, backup, in_use};
use std::path::Path;

fn config_in(root: &Path) -> CollectorConfig {
    CollectorConfig {
        data_dir: root.join("collector"),
        ferry_outbox: root.join("outbox"),
        config_inbox: root.join("config-inbox"),
        passphrase: "p".into(),
        bind: "127.0.0.1:0".into(),
    }
}

#[test]
fn t87_10_服务在跑不许恢复_停了才行() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path());
    let backup_dir = dir.path().join("backups");
    config.initialize().unwrap();
    let info = backup::run(&config.data_dir, &backup_dir).unwrap();
    let database = config.data_dir.join("collector.db");
    let add = |id: i64| config.connect().unwrap().execute("INSERT INTO templates(id, name, version) VALUES (?, '备份之后加的', 1)", [id]).unwrap();
    let templates = || config.connect().unwrap().query_row("SELECT COUNT(*) FROM templates", [], |r| r.get::<_, i64>(0)).unwrap();
    add(1);

    // 网页与后台可以同时在用；只要还有一个没停就拒绝，说清先停什么，库不动
    let (web, worker) = (in_use::hold(&config.data_dir).unwrap(), in_use::hold(&config.data_dir).unwrap());
    let refused = backup::restore(&config.data_dir, &backup_dir, &info.id, false).unwrap_err().to_string();
    assert!(refused.contains("还在运行") && refused.contains("库没有动") && refused.contains("equip-collector-worker"), "{refused}");
    drop(web);
    assert!(backup::restore(&config.data_dir, &backup_dir, &info.id, false).is_err(), "后台还没停");
    assert_eq!(templates(), 1, "被拒时库原样");
    assert!(!backup_dir.read_dir().unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("replaced-")), "没有挪走任何文件");

    // 运行期间备份照常能做
    backup::run(&config.data_dir, &backup_dir).unwrap();

    // 恢复进行中：服务起不来，说清等一等
    drop(worker);
    let claim = in_use::claim_for_restore(&config.data_dir).unwrap();
    assert!(in_use::hold(&config.data_dir).unwrap_err().to_string().contains("正在恢复"));
    drop(claim);

    backup::restore(&config.data_dir, &backup_dir, &info.id, false).expect("都停了可以恢复");
    assert!(database.exists());
    assert_eq!(templates(), 0, "回到备份时的样子");
    in_use::hold(&config.data_dir).expect("恢复完照常启动");
}

#[test]
fn t87_10_后台进程真跑着时恢复被拒() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path());
    let backup_dir = dir.path().join("backups");
    config.initialize().unwrap();
    let info = backup::run(&config.data_dir, &backup_dir).unwrap();
    // 网页服务真起来（端口 0 由系统分配），不只是单独拿锁。启动那一刻正好撞上下面循环里的恢复时服务会按设计拒起，
    // 现场由 systemd 重启它，这里同样重试，否则用例偶尔会空等到超时
    let serving = config.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        while runtime.block_on(ei_collector::serve(serving.clone())).is_err() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match backup::restore(&config.data_dir, &backup_dir, &info.id, false) {
            Err(error) => break assert!(error.to_string().contains("还在运行"), "{error:#}"),
            Ok(_) => assert!(std::time::Instant::now() < deadline, "网页服务起来之后还能恢复"),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
