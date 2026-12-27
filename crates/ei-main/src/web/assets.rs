//! 后台页面的样式、脚本与图标（工单 #67 ③）：单独成文件、网址带内容指纹、浏览器长期缓存，
//! 每次打开页面只传正文；内容变了指纹跟着变，升级后不会用到旧样式。编译进程序，不读磁盘，离线内网可用。

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::sync::LazyLock;

/// 一个静态文件。
struct Asset {
    name: &'static str,
    content_type: &'static str,
    body: &'static str,
    gzip: Vec<u8>,
    version: String,
}

impl Asset {
    fn new(name: &'static str, content_type: &'static str, body: &'static str) -> Asset {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        // 写进内存不会失败；万一失败就发原文
        let gzip = encoder.write_all(body.as_bytes()).and_then(|()| encoder.finish()).unwrap_or_default();
        let version = Sha256::digest(body.as_bytes()).iter().take(5).map(|b| format!("{b:02x}")).collect();
        Asset { name, content_type, body, gzip, version }
    }
}

static ASSETS: LazyLock<[Asset; 3]> = LazyLock::new(|| {
    [
        Asset::new("app.css", "text/css; charset=utf-8", include_str!("../../static/app.css")),
        Asset::new("app.js", "text/javascript; charset=utf-8", include_str!("../../static/app.js")),
        Asset::new("icons.svg", "image/svg+xml", include_str!("../../static/icons.svg")),
    ]
});

/// 页面里引用的网址（带指纹）。
pub fn url(name: &str) -> String {
    let version = ASSETS.iter().find(|a| a.name == name).map(|a| a.version.as_str()).unwrap_or_default();
    format!("/static/{name}?v={version}")
}

/// GET /static/{name}：不含任何业务数据，不查库、不认身份（正式部署时网关仍先过统一认证）。
pub async fn serve(axum::extract::Path(name): axum::extract::Path<String>, headers: HeaderMap) -> Response {
    let Some(asset) = ASSETS.iter().find(|a| a.name == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let wants_gzip = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("gzip"));
    let compressed = wants_gzip && !asset.gzip.is_empty();
    let mut response = if compressed { asset.gzip.clone().into_response() } else { asset.body.into_response() };
    let set = response.headers_mut();
    set.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    set.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    set.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if compressed {
        set.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 样式不超过8kb_脚本不超过12kb_网址带指纹() {
        // 设计稿的体积预算（按浏览器支持的压缩后大小算）
        for (name, limit) in [("app.css", 8 * 1024), ("app.js", 12 * 1024), ("icons.svg", 4 * 1024)] {
            let asset = ASSETS.iter().find(|a| a.name == name).expect("有这个文件");
            assert!(!asset.gzip.is_empty() && asset.gzip.len() <= limit, "{name} 压缩后 {} 字节，超出 {limit}", asset.gzip.len());
        }
        assert!(url("app.css").starts_with("/static/app.css?v=") && url("app.css").len() == "/static/app.css?v=".len() + 10);
    }
}
