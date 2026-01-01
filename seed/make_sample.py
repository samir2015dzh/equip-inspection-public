# -*- coding: utf-8 -*-
"""生成样例文件：点检表模板 Excel + 样例设备名单 Excel（全部为虚构数据，不含任何真实厂内信息）。

在双端架构里的位置：开发辅助脚本，只在需要重做样例时手工运行；生成的两个文件已提交在 sample/ 目录，
种子脚本与冒烟脚本直接读取它们，运行环境不再每次重新生成（避免文件每次变化）。

模板格式（common/excel_import.py 按这个格式解析；真实模板到手后再按实物调整，见待明确清单第 5 项）：
  第1行：表标题（合并单元格，含「点检表」）
  第2行：表头 序号|点检部位|点检项目|点检标准|点检方法|周期|正常范围
  第3行起：每行一个点检项。所有项都是每班填写的日检项（需求§1、§10）；数值项在「正常范围」写区间。

用法：在仓库根目录执行 python -m seed.make_sample
"""
import os
from openpyxl import Workbook
from openpyxl.styles import Alignment, Font

SAMPLE_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "sample")

# 样例点检项（虚构）：部位, 项目, 标准, 方法, 周期, 正常范围
ITEMS = [
    ("主轴系统", "主轴运转声音", "运转平稳，无异常噪声、振动", "听诊、目视", "日检", ""),
    ("润滑系统", "润滑油油位", "油位在油标上下刻度线之间", "目视", "日检", ""),
    ("润滑系统", "导轨润滑油膜", "导轨面油膜均匀，无干摩擦痕迹", "目视", "日检", ""),
    ("液压系统", "液压系统油压", "压力表读数稳定，无明显波动", "仪表读取", "日检", "0.4–0.6 MPa"),
    ("气动系统", "气源处理压力", "三联件压力表读数在规定范围", "仪表读取", "日检", "0.5–0.7 MPa"),
    ("电气系统", "电气柜内温度", "柜内通风良好，温度在规定范围", "温度计", "日检", "15–40 ℃"),
    ("冷却系统", "冷却液液位", "液位不低于下限刻度，冷却液无变质", "目视", "日检", ""),
    ("防护装置", "防护门安全联锁", "开门即停机，联锁动作可靠", "试动作", "日检", ""),
    ("安全装置", "急停按钮功能", "按下急停设备立即停止，复位正常", "试动作", "日检", ""),
    ("排屑系统", "排屑器运转", "运转正常，无卡滞、异响", "目视", "日检", ""),
    ("紧固状态", "地脚螺栓紧固", "地脚螺栓无松动，设备无异常晃动", "目视、手感", "日检", ""),
]

# 样例设备（虚构编号与事业部）：设备编号, 设备名称, 事业部, 班组, 类别, 应检班次, 状态, 绑定模板
DEVICES = [
    ("101-01", "数控车床 CK6140", "精密加工事业部", "甲班组", "数控车床", "早,中,晚", "在用", "数控机床日常点检表"),
    ("101-02", "数控车床 CAK5085", "精密加工事业部", "甲班组", "数控车床", "早,中,晚", "在用", "数控机床日常点检表"),
    ("101-03", "立式加工中心 VMC850", "精密加工事业部", "乙班组", "加工中心", "早,中", "在用", "数控机床日常点检表"),
    ("101-04", "数控磨床 MK1332", "精密加工事业部", "乙班组", "数控磨床", "早", "在用", "数控机床日常点检表"),
    ("201-01", "数控车床 CK6150", "重型装配事业部", "丙班组", "数控车床", "早,中,晚", "在用", "数控机床日常点检表"),
    ("201-02", "钻攻中心 T-500", "重型装配事业部", "丙班组", "加工中心", "早,中", "在用", "数控机床日常点检表"),
    ("201-03", "数控铣床 XK7136", "重型装配事业部", "丁班组", "数控铣床", "早,中,晚", "在用", "数控机床日常点检表"),
    ("201-04", "数控车床 CAK6140", "重型装配事业部", "丁班组", "数控车床", "早,中,晚", "封存", "数控机床日常点检表"),
]


def write_template(path):
    """写样例点检表模板。"""
    workbook = Workbook()
    sheet = workbook.active
    sheet.title = "数控机床点检表"
    sheet.merge_cells("A1:G1")
    sheet["A1"].value = "数控机床日常点检表（样例模板）"
    sheet["A1"].font = Font(bold=True, size=14)
    sheet["A1"].alignment = Alignment(horizontal="center")
    for column, header in enumerate(["序号", "点检部位", "点检项目", "点检标准", "点检方法", "周期", "正常范围"], 1):
        sheet.cell(row=2, column=column, value=header).font = Font(bold=True)
    for number, item in enumerate(ITEMS, 1):
        sheet.cell(row=2 + number, column=1, value=number)
        for column, value in enumerate(item, 2):
            sheet.cell(row=2 + number, column=column, value=value)
    for column, width in zip("ABCDEFG", [6, 14, 20, 36, 12, 8, 14]):
        sheet.column_dimensions[column].width = width
    workbook.save(path)


def write_devices(path):
    """写样例设备名单。"""
    workbook = Workbook()
    sheet = workbook.active
    sheet.title = "设备名单"
    for column, header in enumerate(["设备编号", "设备名称", "事业部", "班组", "类别", "应检班次", "状态", "绑定模板"], 1):
        sheet.cell(row=1, column=column, value=header).font = Font(bold=True)
    for row, device in enumerate(DEVICES, 2):
        for column, value in enumerate(device, 1):
            sheet.cell(row=row, column=column, value=value)
    workbook.save(path)


def main():
    os.makedirs(SAMPLE_DIR, exist_ok=True)
    template_path = os.path.join(SAMPLE_DIR, "样例点检表模板-数控机床.xlsx")
    devices_path = os.path.join(SAMPLE_DIR, "样例设备名单.xlsx")
    write_template(template_path)
    write_devices(devices_path)
    print("已生成：", template_path, devices_path)


if __name__ == "__main__":
    main()
