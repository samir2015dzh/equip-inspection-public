-- 第 16 版（工单 #77②）：逐项结果多记两样「这一版记录自己带来的原始情况」，供同班更早的版本晚到时重新比较用。
--   同班几个版本分在不同摆渡包里、改单版先导入时，改单版入账那一刻没有「上一版」可比，「误填」成不成立、故障照沿不沿用都定不下来；
--   等更早的版本到了要回补（crate::ferry_import::pg::realign_later_versions），就得知道改单版当初自己报了什么：
--   misfiled_claimed：操作者在这一版给这一项勾了「误填」（原始申明）。misfiled 列仍是核定后的结论（上一版确为异常、本版改回正常才成立）。
--   own_fault_photos：这一版给这一项自带了几张故障照（含认不出格式、没存下来的）；0 = 没带，故障照沿用上一版的。
--   两列都有缺省值 0，加列不重写表；升级前入账的行为 0，回补时按已有的 misfiled、fault_inherited、fault_files 推断（见上述函数的注释）。
--   从 SQLite 旧库搬数（#45）、从旧备份恢复后补迁移的口径不受影响。
ALTER TABLE submission_items ADD COLUMN misfiled_claimed BIGINT NOT NULL DEFAULT 0;
ALTER TABLE submission_items ADD COLUMN own_fault_photos BIGINT NOT NULL DEFAULT 0;
