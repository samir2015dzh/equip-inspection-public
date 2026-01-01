-- 第 12 版（工单 #57）：名单导入确认提交中途被打断后不再卡在「提交中」。
--   原写法（#43）：认领（待确认 → 提交中）、逐行短事务、收尾（提交中 → 已提交）三步各自成事务，逐行结果只在收尾时一次写进
--   results_json。认领之后、收尾之前出临时故障或进程死掉，批次永远停在「提交中」，重试一律拒做，已落库的行也看不到结果。
--   本版：
--   1. device_import_row_results：逐行结果单独一张表，每行一条，和这一行对设备档案的改动**在同一个事务里**提交——
--      这一行要么「档案改了 + 结果记了」，要么都没发生。重做时按这张表跳过已做的行，不重复建档、不丢结果。
--      主键（批次, 行号）兜底：同一件任务被两个执行者同时做（租约到期误判），后到的那一行撞主键整行回滚，不会落两次。
--   2. device_import_batches 加两列：
--      commit_owner：当前持有「提交中」认领的执行方（报表任务按「报表任务 <任务号>」，同一件任务重做时凭它接着做）；
--      commit_heartbeat_at：认领或最近一行做完的库时刻（与任务队列同格式的 UTC 文本，按字符串比较先后）。
--      超过中断判定时长（MAIN_IMPORT_COMMIT_STALE_MINUTES，默认 10 分钟）没有进展的「提交中」批次，有权确认的人再点确认即可接续。
--      升级前就卡住的旧批次两列为空，按已中断处理。
--   新列可空、新表为空，从 SQLite 旧库搬数（#45）的口径不受影响。逐行结果只追加（应用账号只授 SELECT、INSERT，见 grants.rs）。

ALTER TABLE device_import_batches ADD COLUMN commit_owner TEXT;
ALTER TABLE device_import_batches ADD COLUMN commit_heartbeat_at TEXT;

CREATE TABLE device_import_row_results(                -- 名单导入逐行提交结果（#57）
    batch_id BIGINT NOT NULL REFERENCES device_import_batches(id),
    line BIGINT NOT NULL,                              -- Excel 行号
    code TEXT NOT NULL,                                -- 设备编号
    ok BIGINT NOT NULL CHECK (ok IN (0, 1)),           -- 1 = 成功
    message TEXT NOT NULL,                             -- 已新增 / 已更新 / 失败原因
    done_by TEXT NOT NULL,                             -- 认领方（报表任务 <任务号>）
    done_at TEXT NOT NULL,                             -- 库时刻（UTC 文本）
    PRIMARY KEY (batch_id, line)
);

-- 只追加护栏（同第 1 版留痕表口径：表主人也改删不了；应用账号另在 grants.rs 只授 SELECT、INSERT）
CREATE TRIGGER device_import_row_results_append_only BEFORE UPDATE OR DELETE ON device_import_row_results FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER device_import_row_results_no_truncate BEFORE TRUNCATE ON device_import_row_results FOR EACH STATEMENT EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
