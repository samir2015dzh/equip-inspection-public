-- 主系统 PostgreSQL 建库与账号（工单 #41 起，#46 定基线）。超级账号执行，可重复执行（已有的跳过，口令按本次参数重设）。
--   psql -v ON_ERROR_STOP=1 -v migrator_password=… -v app_password=… -v monitor_password=… -d postgres -f bootstrap.sql
-- 用超级账号连 postgres 库执行。compose 由 init/01-equip.sh 在首次初始化时调用；裸机由 setup-host.sh 调用。口令从环境变量来，不进仓库。
--
-- 三个账号（最小权限，见 docs/postgres-ops.md「账号与口令」）：
--   equip_migrator：迁移账号，库与表的主人，只给发版时的 `equip-inspection main pg migrate`（及 #44 恢复写回）用；
--   equip_app：应用账号，只读写数据；表级权限由迁移命令按清单下发（crates/ei-main/src/pg/grants.rs）；
--   equip_monitor：监控账号，只有 pg_monitor（看连接、锁、统计、WAL 目录），读不到任何业务表，运维页与巡检命令用。
-- 超级账号 postgres 只给运维在库服务器本机用（pg_hba 只放本机套接字），应用与监控都不持有。

SELECT format('CREATE ROLE equip_migrator LOGIN PASSWORD %L', :'migrator_password')
 WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'equip_migrator') \gexec
SELECT format('CREATE ROLE equip_app LOGIN PASSWORD %L', :'app_password')
 WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'equip_app') \gexec
SELECT format('CREATE ROLE equip_monitor LOGIN PASSWORD %L', :'monitor_password')
 WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'equip_monitor') \gexec
SELECT format('ALTER ROLE equip_migrator LOGIN PASSWORD %L', :'migrator_password') \gexec
SELECT format('ALTER ROLE equip_app LOGIN PASSWORD %L', :'app_password') \gexec
SELECT format('ALTER ROLE equip_monitor LOGIN PASSWORD %L', :'monitor_password') \gexec

-- 账号级兜底（写操作规矩七）：应用连接池建连时会设更短的值（网页等锁 5 秒、后台 30 秒、事务空闲 60 秒），
-- 这里管的是没走连接池的连接（如运维用应用账号手工连上去），忘提交、等锁不会无限挂着。
ALTER ROLE equip_app SET lock_timeout = '30s';
ALTER ROLE equip_app SET idle_in_transaction_session_timeout = '60s';
-- 监控账号只读、查询快进快出，库忙时也不拖累业务
ALTER ROLE equip_monitor SET default_transaction_read_only = on;
ALTER ROLE equip_monitor SET statement_timeout = '5s';
ALTER ROLE equip_monitor SET lock_timeout = '1s';
GRANT pg_monitor TO equip_monitor;

-- 慢语句汇总（需 shared_preload_libraries 里有 pg_stat_statements，见 conf/equip.conf）。视图本身就汇总全集群各库的语句，
-- 所以建在 postgres 库、不进 equip 库：业务库的 public 模式里只放迁移建的表（应用账号授权按整个模式下发）。监控账号凭 pg_monitor 可读。
CREATE EXTENSION IF NOT EXISTS pg_stat_statements;

-- 按字节序排序、按 UTF-8 认字符：业务日、时刻、编号都靠它比较先后，程序建表前会核对（crates/ei-main/src/pg/migrate.rs 的 DATABASE_LOCALE）
SELECT $$CREATE DATABASE equip OWNER equip_migrator TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER libc LC_COLLATE 'C' LC_CTYPE 'C.UTF-8'$$
 WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = 'equip') \gexec
REVOKE ALL ON DATABASE equip FROM PUBLIC;
GRANT CONNECT ON DATABASE equip TO equip_app, equip_monitor;

\connect equip
ALTER SCHEMA public OWNER TO equip_migrator;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
