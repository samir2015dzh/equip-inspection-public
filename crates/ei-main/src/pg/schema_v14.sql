-- 第 14 版（工单 #64）：短暂故障自己恢复、后台停了首页看得见。
--   1. background_processes：后台进程（main worker、main backup-worker）每 30 秒报到一次，一个进程一行（只更新、不追加）。
--      网页按库时钟看多久没报到，超时就在页面顶部告警；problems_json 是进程自己查出的毛病（哪条线程卡住、连续出什么错）。
--      它是运行状态不是业务数据，恢复备份后几十秒内由活着的进程重新报到。
--   2. 两条索引：包内逐条结果按包文件名查（重跑时接着上次的结果，现在每个包都查一次）、导入流水按包编号查（心跳包不重复记账）。
--   新表为空，从 SQLite 旧库搬数（#45）的口径不受影响。
CREATE TABLE background_processes(
    name TEXT PRIMARY KEY,                  -- 进程名（见 watchdog.rs）
    started_at TEXT NOT NULL,               -- 本次启动时刻（库时钟，UTC 文本）
    beat_at TEXT NOT NULL,                  -- 最近一次报到时刻（库时钟，UTC 文本）
    problems_json TEXT NOT NULL             -- 进程自己查出的毛病：JSON 字符串数组，给人看的整句
);
CREATE INDEX idx_ferry_records_filename ON ferry_records(filename);
CREATE INDEX idx_ferry_imports_pkg ON ferry_imports(pkg_id);
