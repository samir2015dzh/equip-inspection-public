-- 第 2 版（工单 #42）：主系统任务队列改为多个执行者同时领取。
--   claimed_by：领走它的执行者（进程-车道-序号-随机串），完成与记失败都要求是本执行者，租约过期被别人接手后旧执行者写不回去；
--   lease_until：租约到期时刻（UTC 文本，按库的时钟算，各进程不必对表）；执行者处理途中定期续租，进程死了租约到期即可被任何执行者回收。
--   ei_utc_text：把库时钟转成与队列其余时刻同一格式的 UTC 文本（2026-12-13T08:00:00.000Z），按字符串比较先后。
ALTER TABLE task_queue ADD COLUMN claimed_by TEXT;
ALTER TABLE task_queue ADD COLUMN lease_until TEXT;
CREATE INDEX idx_task_queue_lease ON task_queue(lease_until) WHERE state = 'running';
CREATE FUNCTION ei_utc_text(moment timestamptz) RETURNS text LANGUAGE sql STABLE AS
$$ SELECT to_char(moment AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') $$;
