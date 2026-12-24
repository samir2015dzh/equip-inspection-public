-- 第 4 版（工单 #42，应 #43 第 5 条「请求线程里的重活改后台任务」）：报表车道的任务登记与结果。
--   矩阵导出、标签 PDF、补出汇总包、名单导入确认由网页登记成任务（task_queue 里种类 report_*），后台进程的报表车道执行；
--   本表一行对应一个这样的任务，存「谁要的、要什么、做到哪了、结果在哪」，页面看进度、取下载都查本表。
--   task_id：与 task_queue.id 相同（同一事务里一起登记）；task_queue 里的完成行按保留天数清掉后，本行仍在，到期由报表文件清理一起删。
--   params_key：参数规范化后的摘要（种类 + 申请人 + 参数），同一人同一参数还没做完时再点一次，返回原任务，不重复登记。
--   progress_*：执行者在两段工作之间写的进度（单行更新、自成短事务，至多每 0.5 秒一次）。
--   finished_at 非空 = 做完：refused 非空表示业务上做不了（参数不对、没有数据等，不重试），否则 summary/file_* 是结果。
--   文件放在 数据目录/report_jobs/<task_id>/ 下，不进库。
CREATE TABLE report_jobs(
    task_id BIGINT PRIMARY KEY,
    kind TEXT NOT NULL,
    requested_by TEXT NOT NULL,
    params_json TEXT NOT NULL,
    params_key TEXT NOT NULL,
    title TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    progress_done BIGINT NOT NULL DEFAULT 0,
    progress_total BIGINT NOT NULL DEFAULT 0,
    progress_note TEXT NOT NULL DEFAULT '',
    progress_at TEXT,
    finished_at TEXT,
    summary TEXT,
    refused TEXT,
    file_name TEXT,
    content_type TEXT,
    file_size BIGINT
);
CREATE INDEX idx_report_jobs_requester ON report_jobs(requested_by, task_id DESC);
CREATE UNIQUE INDEX idx_report_jobs_open_key ON report_jobs(params_key) WHERE finished_at IS NULL;
CREATE INDEX idx_report_jobs_finished ON report_jobs(finished_at) WHERE finished_at IS NOT NULL;
