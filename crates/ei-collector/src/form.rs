//! 表单与上传解析（采集端网页层）：把 multipart（带照片）或普通 urlencoded 表单统一读成「字段 + 文件」。
//!
//! 在双端架构里的位置：采集端网页请求的入口检查。上传大小上限在这里把关（#9 第 1 条）：
//! 单张照片超过上限的不收、记下来由页面当场提示；整个表单超过上限由框架层的请求体上限拦下（413，页面给明确说明）。

use axum::extract::{FromRequest, Multipart, Request};
use axum::http::header::CONTENT_TYPE;
use std::collections::HashMap;

const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// 上传大小上限（可用环境变量配置）。
#[derive(Debug, Clone, Copy)]
pub struct UploadLimits {
    /// 单张照片上限：手机原图一般 3–10 MB，默认 15 MB（COLLECTOR_MAX_PHOTO_MB）
    pub max_photo_bytes: usize,
    /// 单次提交总大小上限：铭牌照 + 若干故障照，默认 60 MB（COLLECTOR_MAX_FORM_MB）
    pub max_form_bytes: usize,
}

fn megabytes_from_env(name: &str, default_mb: f64) -> usize {
    let value = std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default_mb);
    (value * BYTES_PER_MB) as usize
}

impl UploadLimits {
    /// 从环境变量读。
    pub fn from_env() -> UploadLimits {
        UploadLimits {
            max_photo_bytes: megabytes_from_env("COLLECTOR_MAX_PHOTO_MB", 15.0),
            max_form_bytes: megabytes_from_env("COLLECTOR_MAX_FORM_MB", 60.0),
        }
    }

    /// 单张上限的 MB 数（提示文字用）。
    pub fn photo_mb(&self) -> String {
        format!("{:.0}", self.max_photo_bytes as f64 / BYTES_PER_MB)
    }

    /// 整表上限的 MB 数（提示文字用）。
    pub fn form_mb(&self) -> String {
        format!("{:.0}", self.max_form_bytes as f64 / BYTES_PER_MB)
    }
}

/// 读出来的表单。
#[derive(Debug, Default, Clone)]
pub struct FormData {
    /// 文本字段（同名字段取第一个）
    pub fields: HashMap<String, String>,
    /// 上传的文件（字段名 → 字节）；没选文件的空字段不收
    pub files: HashMap<String, Vec<u8>>,
    /// 超过单张上限被拒收的文件字段名
    pub oversize: Vec<String>,
}

impl FormData {
    /// 取文本字段（去首尾空白），按字符数截断（防超长输入撑库）。
    pub fn text(&self, name: &str, max_chars: usize) -> String {
        self.fields.get(name).map(|v| v.trim().chars().take(max_chars).collect()).unwrap_or_default()
    }

    /// 勾选框是否勾上（值为 1）。
    pub fn checked(&self, name: &str) -> bool {
        self.fields.get(name).is_some_and(|v| v.trim() == "1")
    }

    /// 取一个非空文件的引用。
    pub fn file(&self, name: &str) -> Option<&Vec<u8>> {
        self.files.get(name).filter(|data| !data.is_empty())
    }

    /// 移出一个非空文件（#26 问题②：直接转移所有权，去掉把照片整块 clone 一份的多余拷贝）。
    pub fn take_file(&mut self, name: &str) -> Option<Vec<u8>> {
        self.files.remove(name).filter(|data| !data.is_empty())
    }
}

/// 单个文本字段的字节上限（64 KB；表单里最长的滑块轨迹上限 20000 字符，其余文本 300 字以内，防攻击者用超大文本字段撑爆内存，#26 问题②）。
const MAX_TEXT_FIELD_BYTES: usize = 64 * 1024;
/// 整表请求体在照片总量之外给表单文字与 multipart 分隔符预留的余量（1 MB）。
pub const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

/// 表单读取失败的原因。
#[derive(Debug)]
pub enum FormError {
    /// 整个表单超过上限（或上传中断）
    TooLarge,
    /// 格式不对
    Malformed(String),
}

/// 读小表单请求体（不带照片的路由：滑块校验、免检申报、运维重试等，#26 问题②）：
/// 严格按 `max_bytes` 限制整表与单字段大小，不额外叠加 1 MB 照片余量。
pub async fn read_small_form(request: Request, max_bytes: usize) -> Result<FormData, FormError> {
    read_form_inner(request, 0, max_bytes, max_bytes).await
}

/// 读请求体：multipart 逐块流式读（照片一超过单张上限立刻停止缓存并记下，文本字段限制在 64 KB 内，
/// 总量超过整表上限立刻返回 TooLarge，去掉多余整块拷贝，#26 问题②）；否则按 urlencoded 读。
pub async fn read_form(request: Request, limits: UploadLimits) -> Result<FormData, FormError> {
    let total_limit = limits.max_form_bytes.saturating_add(MULTIPART_OVERHEAD_BYTES);
    read_form_inner(request, limits.max_photo_bytes, MAX_TEXT_FIELD_BYTES, total_limit).await
}

/// 判断 MultipartError 是否因超出请求体大小上限引起（#33 第 3 条）：
/// 优先看 HTTP 状态码（413）并沿标准 `Error::source()` 链查找 axum/http-body 长度上限错误，不再只依赖脆弱的错误文本子串。
fn is_multipart_too_large(error: &axum::extract::multipart::MultipartError) -> bool {
    if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return true;
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(src) = current {
        // http_body_util::LengthLimitError 位于依赖树中，不直接依赖其 crate 时通过类型无关的调试/展示与状态双保险兜底
        let text = src.to_string();
        if text.eq_ignore_ascii_case("length limit exceeded") {
            return true;
        }
        current = src.source();
    }
    false
}

async fn read_form_inner(
    request: Request,
    max_photo_bytes: usize,
    max_text_bytes: usize,
    total_limit: usize,
) -> Result<FormData, FormError> {
    // 预检 Content-Length：声明值已超上限时直接判 TooLarge，无需依赖下游框架报错文本（#33 第 3 条）
    if let Some(declared) = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        if declared > total_limit {
            return Err(FormError::TooLarge);
        }
    }
    let is_multipart = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    let mut form = FormData::default();
    if is_multipart {
        let mut total_bytes: usize = 0;
        let mut multipart = Multipart::from_request(request, &()).await.map_err(|e| FormError::Malformed(e.to_string()))?;
        loop {
            let mut field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(error) => {
                    return Err(if is_multipart_too_large(&error) {
                        FormError::TooLarge
                    } else {
                        FormError::Malformed(error.to_string())
                    });
                }
            };
            let name = field.name().unwrap_or_default().to_string();
            let is_file = field.file_name().is_some();
            let field_limit = if is_file { max_photo_bytes } else { max_text_bytes };
            let mut buffer: Vec<u8> = Vec::new();
            let mut oversize = false;
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        total_bytes = total_bytes.saturating_add(chunk.len());
                        if total_bytes > total_limit {
                            return Err(FormError::TooLarge);
                        }
                        if oversize {
                            // 已判超单张上限：不再往内存塞，继续排空本字段（若整表也超限由上面的 total_bytes 立刻截停）
                            continue;
                        }
                        if buffer.len().saturating_add(chunk.len()) > field_limit {
                            if is_file && max_photo_bytes > 0 {
                                buffer = Vec::new();
                                oversize = true;
                                continue;
                            }
                            return Err(FormError::TooLarge);
                        }
                        buffer.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        return Err(if is_multipart_too_large(&error) {
                            FormError::TooLarge
                        } else {
                            FormError::Malformed(error.to_string())
                        });
                    }
                }
            }
            if is_file {
                if oversize {
                    form.oversize.push(name);
                    continue;
                }
                if buffer.is_empty() {
                    continue;
                }
                form.files.insert(name, buffer);
            } else {
                form.fields.entry(name).or_insert_with(|| String::from_utf8_lossy(&buffer).into_owned());
            }
        }
    } else {
        let axum::Form(pairs): axum::Form<Vec<(String, String)>> =
            axum::Form::from_request(request, &()).await.map_err(|e| {
                if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                    FormError::TooLarge
                } else {
                    FormError::Malformed(e.to_string())
                }
            })?;
        for (name, value) in pairs {
            form.fields.entry(name).or_insert(value);
        }
    }
    Ok(form)
}
