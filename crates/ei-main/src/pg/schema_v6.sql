-- 第 6 版（工单 #47）：按字节序（COLLATE "C"）比较时刻、业务日的两条热路径补上同排序规则的索引。
--   全库的时刻、业务日都是文本，比较与排序一律写 COLLATE "C"（与 SQLite 的二进制比较一致，见 events/pg.rs 模块说明）；
--   而第 1 版的索引按库的默认排序规则建，PostgreSQL 只在排序规则相同时才能用索引做范围比较，
--   于是「某台设备某日以后的班次」「某台设备某时刻以后收到的记录」只能按设备号取出这台设备全部历史再逐行过滤。
--   #47 规模实测（300 台 × 一年）：重算异常事件链的观察查询一次 5 ms、导入与后台更正里每项各查一两次，单次写事务常过 200 ms；
--   补上这两条索引后同一查询约 1.5 ms（不再起并行查询）。原索引仍留着，按默认排序规则的等值查询（同班次对位）照旧用它。
CREATE INDEX idx_submissions_shift_c ON submissions(device_id, biz_date COLLATE "C", shift_key COLLATE "C");
CREATE INDEX idx_submissions_received_c ON submissions(device_id, received_at COLLATE "C");
