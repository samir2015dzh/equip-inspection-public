//! 工单 #31 主系统上线前加固专项测试：
//!   1. 默认 MAIN_BIND 为 127.0.0.1:5002（不默认绑定 0.0.0.0）；
//!   2. HTTPS（X-Forwarded-Proto: https）下 CSRF Cookie 使用 `__Host-ei_csrf` 前缀并带 `Secure`，
//!      且 POST 只认 `__Host-ei_csrf`，拒绝未带前缀的 `ei_csrf`；
//!   3. `api_link_secret` 密钥文件在 Unix 上权限为 0600；
//!   4. PG 备份目录在 Unix 上权限为 0700。

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ei_main::{AppState, DEFAULT_MAIN_BIND, MainConfig, api_tokens, backup, identity, pg, router};
use tower::ServiceExt;

const GW_SECRET: &str = "prod-gateway-secret-31-a8f7c9e2";

fn make_config(dir: &std::path::Path) -> MainConfig {
    MainConfig {
        data_dir: dir.join("data"),
        ferry_inbox: dir.join("inbox"),
        config_outbox: dir.join("outbox"),
        passphrase: "prod-ferry-passphrase-31-7k9m2p4q".into(),
        bind: DEFAULT_MAIN_BIND.into(),
        gateway_secret: GW_SECRET.into(),
        collector_public_url: "https://collector.example.internal".into(),
        logout_url: "https://auth.example.internal/logout".into(),
    }
}

#[test]
fn t31_主系统默认监听为回环地址() {
    assert_eq!(DEFAULT_MAIN_BIND, "127.0.0.1:5002");
}

#[cfg(unix)]
#[test]
fn t31_api_link_secret_文件权限为0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("临时目录");
    let cfg = make_config(dir.path());
    let secret = api_tokens::link_secret(&cfg).expect("生成签名密钥");
    assert!(secret.len() >= 32);
    let path = cfg.data_dir.join(api_tokens::LINK_SECRET_FILE);
    let mode = std::fs::metadata(&path).expect("元数据").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "api_link_secret 权限必须为 0600，实际 {:o}", mode);

    // 即使已有文件权限偏宽，再次读取也会自动收紧到 0600
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("放宽权限");
    let _ = api_tokens::link_secret(&cfg).expect("重读");
    let mode2 = std::fs::metadata(&path).expect("元数据").permissions().mode() & 0o777;
    assert_eq!(mode2, 0o600, "重读 api_link_secret 后应收紧回 0600");
}

#[test]
fn t31_https_csrf_使用host前缀与secure并拒普通cookie() {
    let Some(tdb) = pg::testing::TestDb::create() else {
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    let cfg = make_config(dir.path());
    let db = tdb.db();
    {
        let mut client = db.web().expect("连库");
        pg::write_tx(&mut *client, "建管理员", |tx| {
            identity::pg::save_mapping(tx, "admin31", identity::ROLE_ADMIN, &[], true, "管理员31", "测试", "测试")
        })
        .expect("写映射");
    }
    let _keep = db.clone();
    let app = router(AppState::new(cfg).with_db(db));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");

    rt.block_on(async {
        // 1) 带 X-Forwarded-Proto: https 访问首页 -> 下发 __Host-ei_csrf 且含 Secure
        let req = Request::builder()
            .method("GET")
            .uri("/identities")
            .header("Remote-User", "admin31")
            .header("X-Auth-Gateway-Secret", GW_SECRET)
            .header("X-Forwarded-Proto", "https")
            .body(Body::empty())
            .expect("请求");
        let resp = app.clone().oneshot(req).await.expect("应答");
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with("__Host-ei_csrf="))
            .expect("HTTPS 下必须下发 __Host-ei_csrf Cookie");
        assert!(
            cookie.contains("Path=/") && cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && cookie.contains("; Secure") && !cookie.contains("Domain="),
            "__Host- CSRF Cookie 属性不符：{cookie}"
        );
        let token = cookie.split(';').next().unwrap().strip_prefix("__Host-ei_csrf=").unwrap().to_string();

        // 2) HTTPS 下 POST 仅带无前缀 ei_csrf Cookie -> 拒绝（400）
        let bad_post = Request::builder()
            .method("POST")
            .uri("/identities/save")
            .header("Remote-User", "admin31")
            .header("X-Auth-Gateway-Secret", GW_SECRET)
            .header("X-Forwarded-Proto", "https")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("ei_csrf={token}"))
            .body(Body::from(format!("csrf_token={token}&username=u1&role=管理员")))
            .expect("请求");
        assert_eq!(app.clone().oneshot(bad_post).await.expect("应答").status(), StatusCode::BAD_REQUEST);

        // 3) HTTPS 下 POST 带 __Host-ei_csrf Cookie -> 通过 CSRF 校验（200 OK）
        let ok_post = Request::builder()
            .method("POST")
            .uri("/identities/save")
            .header("Remote-User", "admin31")
            .header("X-Auth-Gateway-Secret", GW_SECRET)
            .header("X-Forwarded-Proto", "https")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("__Host-ei_csrf={token}"))
            .body(Body::from(format!("csrf_token={token}&username=u31&display_name=测试员&role=设备部门")))
            .expect("请求");
        assert_eq!(app.oneshot(ok_post).await.expect("应答").status(), StatusCode::OK);
    });
}

#[cfg(unix)]
#[test]
fn t31_pg备份目录权限为0700() {
    use std::os::unix::fs::PermissionsExt;
    let Some(tdb) = pg::testing::TestDb::create() else {
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    let cfg = make_config(dir.path());
    let backup_dir = dir.path().join("private-backups");
    let ops = backup::open_ops(&cfg).expect("打开备份操作库");
    ops.execute("INSERT OR REPLACE INTO backup_settings(key, value) VALUES ('backup_dir', ?)", [backup_dir.display().to_string()])
        .expect("设备份目录");
    drop(ops);
    let pg_cfg = pg::PgConfig {
        app: tdb.app.clone(),
        migrator: Some(tdb.migrator.clone()),
        app_role: tdb.app_role.clone(),
        web_pool_size: 4,
        background_pool_size: 4,
        web: pg::SessionSettings {
            application_name: "test-web".into(),
            lock_timeout: std::time::Duration::from_secs(5),
            idle_in_transaction: std::time::Duration::from_secs(30),
            statement_timeout: Some(std::time::Duration::from_secs(30)),
        },
        background: pg::SessionSettings {
            application_name: "test-bg".into(),
            lock_timeout: std::time::Duration::from_secs(30),
            idle_in_transaction: std::time::Duration::from_secs(60),
            statement_timeout: None,
        },
    };
    let side = ei_main::main_side::PgMainSide { config: &cfg, pg: &pg_cfg };
    let runner = backup::pg::PgBackup { config: &cfg, pg: &pg_cfg, side: &side };
    let outcome = runner.create_backup("manual", "测试", false, &[]).expect("执行备份");
    assert!(outcome.ok, "备份应成功：{}", outcome.summary);
    let dir_mode = std::fs::metadata(&backup_dir).expect("目录元数据").permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "备份目录权限必须为 0700，实际 {:o}", dir_mode);
}
