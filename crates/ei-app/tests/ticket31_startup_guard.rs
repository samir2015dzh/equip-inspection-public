//! 工单 #31 第 2 条验收测试：真实二进制 `equip-inspection` 在非演示模式（未设 EI_DEMO_MODE=1）下
//! 遇演示口令（demo-only-* / *-change-me）或 SEED_DEMO_IDENTITIES=1 拒绝启动并输出明确中文报错。

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_equip-inspection");

#[test]
fn t31_非演示模式遇演示口令拒绝启动() {
    let dir = tempfile::tempdir().expect("临时目录");
    for (subcmd, env_pairs) in [
        (
            vec!["main", "serve"],
            vec![
                ("AUTH_GATEWAY_SECRET", "demo-only-gateway-secret-change-me"),
                ("FERRY_PASSPHRASE", "prod-passphrase-1234567890abcdef"),
            ],
        ),
        (
            vec!["collector", "serve"],
            vec![
                ("FERRY_PASSPHRASE", "demo-only-ferry-passphrase-change-me"),
                ("COLLECTOR_OPS_KEY", "demo-only-ops-key-change-me"),
            ],
        ),
        (
            vec!["main", "seed"],
            vec![
                ("AUTH_GATEWAY_SECRET", "prod-gw-secret-1234567890abcdef"),
                ("FERRY_PASSPHRASE", "prod-passphrase-1234567890abcdef"),
                ("SEED_DEMO_IDENTITIES", "1"),
            ],
        ),
        (
            vec!["ferry", "--once"],
            vec![("FERRY_PASSPHRASE", "demo-only-ferry-passphrase-change-me")],
        ),
    ] {
        let mut cmd = Command::new(BIN);
        cmd.args(&subcmd)
            .env_clear()
            .env("MAIN_DATA", dir.path().join("main"))
            .env("COLLECTOR_DATA", dir.path().join("collector"))
            .env("FERRY_OUTBOX", dir.path().join("outbox"))
            .env("FERRY_INBOX", dir.path().join("inbox"));
        for (k, v) in &env_pairs {
            cmd.env(k, v);
        }
        let output = cmd.output().expect("运行二进制");
        assert!(!output.status.success(), "{subcmd:?} 在非演示模式下不应启动成功");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("非演示模式") && stderr.contains("EI_DEMO_MODE"),
            "{subcmd:?} 报错应说明非演示模式拒启动与 EI_DEMO_MODE，实际：{stderr}"
        );
    }
}

#[test]
fn t31_开启演示模式后ferry_once可正常通过启动防护() {
    let dir = tempfile::tempdir().expect("临时目录");
    let output = Command::new(BIN)
        .args(["ferry", "--once"])
        .env_clear()
        .env("EI_DEMO_MODE", "1")
        .env("FERRY_PASSPHRASE", "demo-only-ferry-passphrase-change-me")
        .env("FERRY_OUTBOX", dir.path().join("outbox"))
        .env("FERRY_INBOX", dir.path().join("inbox"))
        .env("CONFIG_OUTBOX", dir.path().join("cfg-outbox"))
        .env("CONFIG_INBOX", dir.path().join("cfg-inbox"))
        .output()
        .expect("运行二进制");
    assert!(
        output.status.success(),
        "显式开启 EI_DEMO_MODE=1 时 ferry --once 应通过启动防护：{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
