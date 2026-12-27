//! 生成管理端网关的【演示用】自签 TLS 证书（#3：Authelia 要求门户与受保护站点都走 https）。
//!
//! 在双端架构里的位置：只服务管理端网关（deploy/gateway）。docker compose 的 gateway-cert 服务启动时运行
//! `equip-inspection make-demo-cert /certs`，证书写进 gateway-certs 卷；已存在就不重新生成。
//! 证书覆盖两个演示域名（example.com 下的占位名），正式部署换成厂内 CA 签发的证书，不要用本命令。

use std::path::Path;

/// 演示域名：管理端与认证门户（保留域 example.com 下的占位名）。
pub const DEMO_HOSTNAMES: [&str; 2] = ["admin.equip-demo.example.com", "auth.equip-demo.example.com"];

/// 在 target 目录生成 gateway.crt / gateway.key；已存在则跳过。返回是否新生成。
pub fn make(target: &Path) -> anyhow::Result<bool> {
    let certificate_path = target.join("gateway.crt");
    let key_path = target.join("gateway.key");
    if certificate_path.exists() && key_path.exists() {
        tracing::info!("演示证书已存在，不重新生成");
        return Ok(false);
    }
    std::fs::create_dir_all(target)?;
    let names: Vec<String> = DEMO_HOSTNAMES.iter().map(|h| h.to_string()).collect();
    let certified = rcgen::generate_simple_self_signed(names)?;
    std::fs::write(&certificate_path, certified.cert.pem())?;
    std::fs::write(&key_path, certified.key_pair.serialize_pem())?;
    tracing::info!("已生成演示证书：{}", certificate_path.display());
    Ok(true)
}
