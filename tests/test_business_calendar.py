# -*- coding: utf-8 -*-
"""业务日历单元测试：班次归属、填写窗口与时效、点检月切分、自然周（需求§6、§10）；
工单 #4：迟交/提前护栏下的时效、操作者可选班次与默认、跨零点归属标签、封账时刻 21 日 06:00。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import unittest
from datetime import date, datetime

from common.business_calendar import (FACTORY_TIMEZONE, TIMING_AFTER_SHIFT, TIMING_BEYOND_GUARD, TIMING_EARLY,
                                      TIMING_LATE, TIMING_ON_TIME, classify_timing, inspection_month_of,
                                      is_month_sealed, month_sealed_at, natural_week_of, previous_inspection_month,
                                      selectable_shifts, shift_label, shift_of, shift_times)


def at(text):
    return datetime.fromisoformat(text).replace(tzinfo=FACTORY_TIMEZONE)


class ShiftTests(unittest.TestCase):
    def test_shift_boundaries(self):
        # 需求§6：晚班 00:00–08:30、早班 08:30–16:30、中班 16:30–24:00；晚班 00:00 起归当日
        self.assertEqual(shift_of(at("2026-12-10T00:00:00")), (date(2026, 12, 10), "night"))
        self.assertEqual(shift_of(at("2026-12-10T08:29:59")), (date(2026, 12, 10), "night"))
        self.assertEqual(shift_of(at("2026-12-10T08:30:00")), (date(2026, 12, 10), "early"))
        self.assertEqual(shift_of(at("2026-12-10T16:30:00")), (date(2026, 12, 10), "mid"))
        self.assertEqual(shift_of(at("2026-12-10T23:59:59")), (date(2026, 12, 10), "mid"))

    def test_other_timezone_input_is_converted(self):
        # 服务器时间若以 UTC 给出，换算成厂内时间再判：UTC 00:40 = 厂内 08:40 早班
        utc = datetime.fromisoformat("2026-12-10T00:40:00+00:00")
        self.assertEqual(shift_of(utc), (date(2026, 12, 10), "early"))

    def test_mid_shift_ends_at_next_midnight(self):
        times = shift_times(date(2026, 12, 10), "mid")
        self.assertEqual(times.window_closes_at, at("2026-12-10T20:00:00"))
        self.assertEqual(times.ends_at, at("2026-12-11T00:00:00"))

    def test_timing_classification(self):
        day = date(2026, 12, 10)
        # 窗口 08:30–12:00 内=按时（含 12:00 整），之后到 16:30 前=逾期补填，
        # 班后 2 小时迟交护栏内（至 18:30 含）=逾期补填（班后迟交），再晚=超出护栏；上班前=提前填写（工单 #4 Q7）
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T08:00:00")), TIMING_EARLY)
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T12:00:00")), TIMING_ON_TIME)
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T12:00:01")), TIMING_LATE)
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T16:30:00")), TIMING_AFTER_SHIFT)
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T18:30:00")), TIMING_AFTER_SHIFT)
        self.assertEqual(classify_timing(day, "early", at("2026-12-10T18:30:01")), TIMING_BEYOND_GUARD)
        self.assertEqual(classify_timing(day, "night", at("2026-12-10T03:30:00")), TIMING_ON_TIME)
        self.assertEqual(classify_timing(day, "night", at("2026-12-10T03:31:00")), TIMING_LATE)


    def test_guards_and_missing_freeze_moment(self):
        times = shift_times(date(2026, 12, 20), "mid")
        self.assertEqual(times.early_opens_at, at("2026-12-20T15:30:00"))       # 提前护栏 1 小时
        self.assertEqual(times.missing_frozen_at, at("2026-12-21T02:00:00"))    # 下班 + 迟交护栏 2 小时才判漏检


class ShiftChoiceTests(unittest.TestCase):
    """工单 #4 第 4 条 Q7 补充：可选班次 = 当前班 + 迟交护栏内的上一班 + 提前护栏内的下一班。"""

    def choices(self, text):
        options, default = selectable_shifts(at(text))
        return [(str(o.biz_date), o.shift_key, o.relation) for o in options], (str(default.biz_date), default.shift_key)

    def test_inside_shift_defaults_to_current(self):
        options, default = self.choices("2026-12-21T12:00:00")
        self.assertEqual(options, [("2026-12-21", "early", "current")])
        self.assertEqual(default, ("2026-12-21", "early"))

    def test_previous_shift_selectable_within_late_guard(self):
        options, default = self.choices("2026-12-21T01:59:00")
        self.assertEqual(options, [("2026-12-20", "mid", "previous"), ("2026-12-21", "night", "current")])
        self.assertEqual(default, ("2026-12-21", "night"))
        options, _ = self.choices("2026-12-21T02:01:00")
        self.assertEqual(options, [("2026-12-21", "night", "current")])

    def test_next_shift_default_within_early_lead_and_belongs_to_its_start_date(self):
        options, default = self.choices("2026-12-20T23:15:00")
        self.assertEqual(options, [("2026-12-20", "mid", "current"), ("2026-12-21", "night", "next")])
        self.assertEqual(default, ("2026-12-21", "night"))          # 归属 21 日晚班，进下一点检月
        self.assertEqual(shift_label(date(2026, 12, 21), "night"), "12 月 21 日 晚班（00:00–08:30）")
        self.assertEqual(inspection_month_of(date(2026, 12, 21)).first_day, date(2026, 12, 21))


class PeriodTests(unittest.TestCase):
    def test_inspection_month(self):
        # 需求§10：点检月 = 上月 21 日至本月 20 日
        month = inspection_month_of(date(2026, 12, 20))
        self.assertEqual((month.first_day, month.last_day), (date(2026, 11, 21), date(2026, 12, 20)))
        month = inspection_month_of(date(2026, 12, 21))
        self.assertEqual((month.first_day, month.last_day), (date(2026, 12, 21), date(2027, 1, 20)))
        month = inspection_month_of(date(2027, 1, 5))
        self.assertEqual((month.first_day, month.last_day), (date(2026, 12, 21), date(2027, 1, 20)))

    def test_previous_inspection_month_on_21st(self):
        # 21 日自动出上一点检月汇总：12-21 当天的上一点检月是 11-21~12-20
        month = previous_inspection_month(date(2026, 12, 21))
        self.assertEqual((month.first_day, month.last_day), (date(2026, 11, 21), date(2026, 12, 20)))

    def test_month_sealed_at_21st_0600(self):
        # 工单 #4 第 5 条②：月度汇总包（封账）从 21 日 00:00 改到 06:00
        month = inspection_month_of(date(2026, 12, 20))
        self.assertEqual(month_sealed_at(month), at("2026-12-21T06:00:00"))
        self.assertFalse(is_month_sealed(date(2026, 12, 20), at("2026-12-21T05:59:59")))
        self.assertTrue(is_month_sealed(date(2026, 12, 20), at("2026-12-21T06:00:00")))

    def test_natural_week(self):
        self.assertEqual(natural_week_of(date(2026, 12, 10)), (date(2026, 12, 7), date(2026, 12, 13)))
        self.assertEqual(natural_week_of(date(2026, 12, 13)), (date(2026, 12, 7), date(2026, 12, 13)))


if __name__ == "__main__":
    unittest.main()
