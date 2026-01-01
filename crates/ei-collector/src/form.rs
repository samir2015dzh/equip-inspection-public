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

    /// 取一个非空文件。
    pub fn file(&self, name: &str) -> Option<&Vec<u8>> {
        self.files.get(name).filter(|data| !data.is_empty())
    }
}

/// 表单读取失败的原因。
#[derive(Debug)]
pub enum FormError {
    /// 整个表单超过上限（或上传中断）
    TooLarge,
    /// 格式不对
    Malformed(String),
}

/// 读请求体：multipart 逐字段读（照片超过单张上限的丢弃并记下），否则按 urlencoded 读。
pub async fn read_form(request: Request, limits: UploadLimits) -> Result<FormData, FormError> {
    let is_multipart = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    let mut form = FormData::default();
    if is_multipart {
        let mut multipart = Multipart::from_request(request, &()).await.map_err(|e| FormError::Malformed(e.to_string()))?;
        loop {
            let field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(error) => {
                    // 超出请求体上限时框架在这里报错（读到一半被截断）
                    let text = error.to_string();
                    return Err(if text.contains("length limit") || error.status().as_u16() == 413 {
                        FormError::TooLarge
                    } else {
                        FormError::Malformed(text)
                    });
                }
            };
            let name = field.name().unwrap_or_default().to_string();
            let is_file = field.file_name().is_some();
            let data = field.bytes().await.map_err(|e| {
                if e.status().as_u16() == 413 { FormError::TooLarge } else { FormError::Malformed(e.to_string()) }
            })?;
            if is_file {
                if data.is_empty() {
                    continue;
                }
                if data.len() > limits.max_photo_bytes {
                    form.oversize.push(name);
                    continue;
                }
                form.files.insert(name, data.to_vec());
            } else {
                form.fields.entry(name).or_insert_with(|| String::from_utf8_lossy(&data).to_string());
            }
        }
    } else {
        let axum::Form(pairs): axum::Form<Vec<(String, String)>> =
            axum::Form::from_request(request, &()).await.map_err(|e| {
                if e.status().as_u16() == 413 { FormError::TooLarge } else { FormError::Malformed(e.to_string()) }
            })?;
        for (name, value) in pairs {
            form.fields.entry(name).or_insert(value);
        }
    }
    Ok(form)
}
