//! 页面模板环境（采集端）：服务端渲染，模板随二进制嵌入（单二进制部署，不依赖外部模板目录）。
//!
//! 在双端架构里的位置：采集端网页层的视图部分。页面模板在 templates/ 下，编译时嵌入二进制；
//! 模板文件名以 .html 结尾，minijinja 对其自动开启 HTML 转义（设备名、签名等一律转义后输出）。

use minijinja::Environment;

/// 嵌入的模板：（名称, 内容）。
const TEMPLATES: &[(&str, &str)] = &[
    ("base.html", include_str!("../templates/base.html")),
    ("scripts.html", include_str!("../templates/scripts.html")),
    ("index.html", include_str!("../templates/index.html")),
    ("message.html", include_str!("../templates/message.html")),
    ("fill.html", include_str!("../templates/fill.html")),
    ("supplement.html", include_str!("../templates/supplement.html")),
    ("submitted.html", include_str!("../templates/submitted.html")),
    ("supplement_submitted.html", include_str!("../templates/supplement_submitted.html")),
    ("exception.html", include_str!("../templates/exception.html")),
    ("hours.html", include_str!("../templates/hours.html")),
    ("hours_hint.html", include_str!("../templates/hours_hint.html")),
    ("fallback.html", include_str!("../templates/fallback.html")),
    // #20 三期（采集端易用性对齐、防滥用、运维页）
    ("device_bar.html", include_str!("../templates/device_bar.html")),
    ("device_state.html", include_str!("../templates/device_state.html")),
    ("guides.html", include_str!("../templates/guides.html")),
    ("fault_slots.html", include_str!("../templates/fault_slots.html")),
    ("fault_photos.html", include_str!("../templates/fault_photos.html")),
    ("slider_widget.html", include_str!("../templates/slider_widget.html")),
    ("slider_page.html", include_str!("../templates/slider_page.html")),
    ("in_page_camera.html", include_str!("../templates/in_page_camera.html")),
    ("history.html", include_str!("../templates/history.html")),
    // 工单 #79③：取回修改凭证后落地页上的提示
    ("edit_recovered.html", include_str!("../templates/edit_recovered.html")),
    ("ops_login.html", include_str!("../templates/ops_login.html")),
    ("ops_queue.html", include_str!("../templates/ops_queue.html")),
    ("ops_guard.html", include_str!("../templates/ops_guard.html")),
];

/// 建模板环境（启动时一次；模板语法错误在这里就报出来）。
pub fn environment() -> anyhow::Result<Environment<'static>> {
    let mut environment = Environment::new();
    for (name, source) in TEMPLATES {
        environment.add_template(name, source)?;
    }
    Ok(environment)
}

/// 渲染一个页面。
pub fn render(environment: &Environment<'static>, name: &str, context: serde_json::Value) -> anyhow::Result<String> {
    Ok(environment.get_template(name)?.render(minijinja::Value::from_serialize(&context))?)
}
