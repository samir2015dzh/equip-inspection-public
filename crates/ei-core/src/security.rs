//! 上线前启动防护与私密文件/目录权限（工单 #31，双端共用）。
//!
//! 在双端架构里的位置：采集端（外网）与主系统（内网）以及模拟摆渡在进程启动阶段统一调用本模块：
//!   1. 非演示模式拒启动（#31 第 2 条）：默认即非演示模式；只有显式设置 `EI_DEMO_MODE=1`（如 compose 演示、本地冒烟）
//!      才放行演示口令（`demo-only-*`、`*-change-me` 等）与演示身份种子（`SEED_DEMO_IDENTITIES=1`），防止带着演示配置误上生产；
//!   2. 文件与目录权限（#31 第 6 条）：密钥文件（如 `api_link_secret`、`backup-signing-ed25519.key`）在 Unix 上强制 0600，
//!      备份目录在 Unix 上强制 0700；Windows 平台靠目录 ACL 保护，此处保持无害通过。

use std::io::Write;
use std::path::Path;

/// 显式开启演示模式的环境变量名：仅本机演示、docker compose 演示与冒烟设为 `1`；正式部署不设或设为 `0`。
pub const DEMO_MODE_ENV: &str = "EI_DEMO_MODE";

/// 需要检查是否为演示口令的明文环境变量清单。
const SECRET_ENV_VARS: &[&str] = &[
    "AUTH_GATEWAY_SECRET",
    "FERRY_PASSPHRASE",
    "COLLECTOR_OPS_KEY",
    "POSTGRES_PASSWORD",
    "EQUIP_APP_PASSWORD",
    "EQUIP_MIGRATOR_PASSWORD",
    "EQUIP_MONITOR_PASSWORD",
];

/// 需要检查连接串口令段的 PostgreSQL URI 环境变量清单。
const URI_ENV_VARS: &[&str] = &[
    "MAIN_PG_URL",
    "MAIN_PG_MIGRATE_URL",
    "MAIN_PG_MONITOR_URL",
];

/// 演示身份种子开关环境变量名：非演示模式下设为 1 必须拒绝启动，防止把演示账号写进正式库。
const SEED_DEMO_IDENTITIES_ENV: &str = "SEED_DEMO_IDENTITIES";

/// 当前进程是否显式开启了演示模式（`EI_DEMO_MODE=1`）。
pub fn is_demo_mode() -> bool {
    std::env::var(DEMO_MODE_ENV).is_ok_and(|value| value.trim() == "1")
}

/// 判断一个口令值是否明显是仓库里的演示值或弱默认值。
pub fn looks_like_demo_secret(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("demo-only")
        || lower.contains("smoke-only")
        || lower.contains("change-me")
        || lower.contains("changeme")
    {
        return true;
    }
    matches!(lower.as_str(), "admin123" | "password" | "123456" | "demo")
}

/// 从 PostgreSQL URI（`postgres://user:pass@host/db`）提取口令并检查是否像演示口令。
pub fn uri_has_demo_password(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return false;
    }
    // 先尝试按标准 URI 提取 user:pass@ 中的 pass 段
    if let Some(rest) = trimmed.split_once("://").map(|(_, r)| r) {
        if let Some((authority, _)) = rest.split_once('@') {
            if let Some((_, password)) = authority.split_once(':') {
                if looks_like_demo_secret(password) {
                    return true;
                }
            }
        }
    }
    // 兼容 key=value 格式的 libpq 连接串（如 `password=demo-only-...`）
    for token in trimmed.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            if k.eq_ignore_ascii_case("password") && looks_like_demo_secret(v.trim_matches('\'')) {
                return true;
            }
        }
    }
    false
}

/// 校验给定的环境变量集合是否允许在指定模式下启动（纯函数，便于单测不污染进程全局环境）。
pub fn validate_startup_env(role: &str, demo_mode: bool, vars: &[(&str, String)]) -> anyhow::Result<()> {
    if demo_mode {
        return Ok(());
    }
    let mut violations: Vec<String> = Vec::new();
    for (name, value) in vars {
        if *name == SEED_DEMO_IDENTITIES_ENV {
            if value.trim() == "1" {
                violations.push(format!("{name}=1（禁止在非演示模式写入演示身份映射）"));
            }
        } else if URI_ENV_VARS.contains(name) {
            if uri_has_demo_password(value) {
                violations.push(format!("{name}（含演示数据库口令）"));
            }
        } else if SECRET_ENV_VARS.contains(name) && looks_like_demo_secret(value) {
            violations.push(format!("{name}（演示口令）"));
        }
    }
    if violations.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "非演示模式（未设置 {DEMO_MODE_ENV}=1）下拒绝启动 {role}：检测到演示口令或演示身份配置：{}。\
         请按 README「正式部署必换清单」替换为正式值；如确系本机演示环境，请显式设置 {DEMO_MODE_ENV}=1。",
        violations.join("、")
    );
}

/// 读取当前进程环境变量并执行启动防护（各服务入口调用）。
pub fn enforce_production_guard(role: &str) -> anyhow::Result<()> {
    let demo_mode = is_demo_mode();
    let mut vars = Vec::new();
    for name in SECRET_ENV_VARS
        .iter()
        .chain(URI_ENV_VARS.iter())
        .chain(std::iter::once(&SEED_DEMO_IDENTITIES_ENV))
    {
        if let Ok(value) = std::env::var(name) {
            vars.push((*name, value));
        }
    }
    validate_startup_env(role, demo_mode, &vars)
}

/// 写出密钥文件并在 Unix 上强制设为 0600（只有本账号可读写，防同机其他用户读走签名密钥）。
pub fn write_secret_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(content)?;
        file.sync_all()?;
        // 显式 chmod 一次，消除 umask 或已有文件权限偏宽的影响
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::File::create(path)?;
        file.write_all(content)?;
        file.sync_all()
    }
}

/// 将已存在的密钥文件在 Unix 上收紧为 0600（老环境升级首次读取时自动补齐权限）。
pub fn tighten_secret_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let _ = path;
    Ok(())
}

/// 创建私密目录（如备份目录）并在 Unix 上强制设为 0700（只许本账号访问）。
pub fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_demo_mode_rejects_demo_secrets_and_identities() {
        let vars = vec![
            ("AUTH_GATEWAY_SECRET", "demo-only-gateway-secret-change-me".into()),
            ("FERRY_PASSPHRASE", "demo-only-ferry-passphrase-change-me".into()),
            ("COLLECTOR_OPS_KEY", "demo-only-ops-key-change-me".into()),
            ("MAIN_PG_URL", "postgres://equip_app:demo-only-app-password-change-me@postgres:5432/equip".into()),
            ("SEED_DEMO_IDENTITIES", "1".into()),
        ];
        let err = validate_startup_env("main serve", false, &vars).expect_err("非演示模式必须拒绝演示值");
        let msg = format!("{err:#}");
        assert!(msg.contains("AUTH_GATEWAY_SECRET"));
        assert!(msg.contains("FERRY_PASSPHRASE"));
        assert!(msg.contains("COLLECTOR_OPS_KEY"));
        assert!(msg.contains("MAIN_PG_URL"));
        assert!(msg.contains("SEED_DEMO_IDENTITIES"));

        // 显式开启演示模式时放行
        validate_startup_env("main serve", true, &vars).expect("演示模式放行演示值");
    }

    #[test]
    fn non_demo_mode_allows_strong_production_values() {
        let vars = vec![
            ("AUTH_GATEWAY_SECRET", "9f4b2c7e1a8d6f034c2e9b1a5d7f8e0c".into()),
            ("FERRY_PASSPHRASE", "k8P2mX9vL4nQ7rT1wZ6cB3fH5jN0sV8y".into()),
            ("COLLECTOR_OPS_KEY", "ops-prod-39f7e1c4b2a8".into()),
            ("MAIN_PG_URL", "postgres://equip_app:prod_App_7x9K2m@10.10.0.5:5432/equip".into()),
            ("SEED_DEMO_IDENTITIES", "0".into()),
        ];
        validate_startup_env("main serve", false, &vars).expect("正式口令应正常通过");
    }

    #[test]
    fn uri_password_detection_supports_uri_and_kv() {
        assert!(uri_has_demo_password("postgres://equip_app:demo-only-app@db:5432/equip"));
        assert!(uri_has_demo_password("host=127.0.0.1 user=equip_app password=change-me-123 dbname=equip"));
        assert!(!uri_has_demo_password("postgres://equip_app:ci-app@127.0.0.1:5432/equip"));
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_0600_and_private_dir_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("临时目录");
        let backup_dir = dir.path().join("backup-private");
        ensure_private_dir(&backup_dir).expect("建私密目录");
        let dir_mode = std::fs::metadata(&backup_dir).expect("元数据").permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "私密目录应为 0700");

        let secret = dir.path().join("api_link_secret");
        write_secret_file(&secret, b"0123456789abcdef0123456789abcdef").expect("写密钥文件");
        let file_mode = std::fs::metadata(&secret).expect("元数据").permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "密钥文件应为 0600");
    }
}
