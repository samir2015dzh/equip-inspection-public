-- 第 11 版（工单 #56）：取包时间对账按心跳的主系统处理时刻（字节序）查「已确认水位线」与最近偏快量，补同排序规则的索引。
--   全库时刻比较与排序一律写 COLLATE "C"（见第 6 版说明）；第 1 版的 idx_ferry_heartbeats_received 按默认排序规则建，
--   带 COLLATE "C" 的范围查询与排序用不上它。心跳默认每分钟一条、保留 30 天，约四万多行；导入车道每个包查两次，
--   补上这条索引后两次查询都只走索引取一两行。已有的时钟偏移告警、心跳清理同样受益。原索引留着不动。
CREATE INDEX idx_ferry_heartbeats_received_c ON ferry_heartbeats(received_at COLLATE "C");
