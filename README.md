# Equipment Inspection Demo (Sanitized Public CI Mirror)

本仓库为设备点检系统原型的**脱敏公开 CI 镜像仓**，仅用于公开运行自动化构建、静态检查、单元测试、端到端冒烟与恢复/切换演练。

- 架构：Rust 单二进制多角色（`equip-inspection`）+ 采集端 SQLite + 主系统 PostgreSQL 18 + Authelia/Nginx 演示网关，并保留早期 Python 参照实现供行为对拍。
- 所有样例模板、设备名单、演示账号（`*@equip-demo.example.com`）及演示口令均为虚构测试数据，不包含任何真实组织、个人或生产环境信息。
- 本仓库由脱敏导出脚本以单提交快照方式自动同步，不在此处直接维护需求文档或手工修改代码。

## 本地运行与验证

```bash
# 单元与集成测试（设置 EI_TEST_PG_URL 以运行 PostgreSQL 18 集成测试）
cargo test --workspace --locked

# 构建发行版二进制与冒烟工具
cargo build --release --locked -p ei-app -p ei-smoke

# 本地进程方式端到端冒烟与恢复演练
target/release/ei-smoke --local --bin target/release/equip-inspection --sample-dir sample
target/release/ei-smoke --restore-drill --bin target/release/equip-inspection --sample-dir sample

# Docker Compose 演示环境与经网关冒烟
docker compose up --build -d
docker compose run --rm tester ei-smoke \
  --collector-url http://collector:5001 \
  --main-url https://admin.equip-demo.example.com:8443 \
  --auth-url https://auth.equip-demo.example.com:8443 --insecure
```
