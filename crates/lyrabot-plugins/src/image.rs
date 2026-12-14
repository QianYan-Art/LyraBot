//! image_generate：OpenAI Images 兼容接口（kind = "openai_images"）。
//! 无输入图走 /images/generations（JSON），有输入图走 /images/edits（multipart）。
//! 沿用 Hermes 已验证的规则：HTTP 200 但正文带 error 视为失败；实际尺寸与请求比例不符时提示。

use crate::Host;
use crate::media::{Denied, image_info, read_capped, save, within};
use async_trait::async_trait;
use base64::Engine;
use lyrabot_agent::{Tool, ToolCtx, ToolOutput};
use lyrabot_core::ToolSpec;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 生图接口响应体上限：实测单张 JSON（b64）约 4 MB，n=4 约 17 MB，留 2 倍余量。
const RESPONSE_LIMIT: usize = 32 * 1024 * 1024;
/// URL 下载的结果图与输入参考图上限：实测单张 PNG 约 3 MB。
const DOWNLOAD_LIMIT: usize = 20 * 1024 * 1024;
/// 生成请求遇到 5xx/429 时重试前的等待。
const RETRY_WAIT: Duration = Duration::from_secs(2);

pub struct ImageGenerate {
    spec: ToolSpec,
    host: Host,
}

fn size_of(aspect: &str) -> (&'static str, f64) {
    match aspect {
        "landscape" => ("1536x1024", 1.5),
        "portrait" => ("1024x1536", 2.0 / 3.0),
        _ => ("1024x1024", 1.0),
    }
}

impl ImageGenerate {
    pub fn new(host: Host) -> Self {
        let spec = ToolSpec {
            name: "image_generate".into(),
            description: "生成或修改图片，成功后图片会自动随回复发出，不用在文字里贴路径。prompt 写清画面内容、风格与构图。\
                aspect_ratio：square（默认）/ landscape 横图 / portrait 竖图。要求低/中/高质量时传 quality=low/medium/high，没说就不传。\
                改图或参考图时把图片的本地路径或 URL 放进 input_images，局部重绘再给 mask。生成需要几十秒到数分钟。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string"},
                    "aspect_ratio": {"type": "string", "enum": ["square", "landscape", "portrait"]},
                    "quality": {"type": "string", "enum": ["low", "medium", "high"]},
                    "n": {"type": "integer", "minimum": 1, "maximum": 4},
                    "input_images": {"type": "array", "items": {"type": "string"}},
                    "mask": {"type": "string"}
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        };
        Self { spec, host }
    }

    /// 下载图片：非 2xx 报错，正文超过 [`DOWNLOAD_LIMIT`] 中止。
    async fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        let resp = self.host.http.get(url).timeout(Duration::from_secs(60)).send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        read_capped(resp, DOWNLOAD_LIMIT).await
    }

    /// 读取输入图：URL 下载；本地路径解析真实路径后须位于 `roots`（媒体、收件、工作目录）之内，防止越权读取其他文件。
    async fn load_image(&self, r: &str, roots: &[&Path]) -> Result<(Vec<u8>, String), String> {
        if r.starts_with("http://") || r.starts_with("https://") {
            let b = self.download(r).await.map_err(|e| format!("下载 {r} 失败：{e}"))?;
            let ext = image_info(&b).map(|i| i.0).unwrap_or("png");
            return Ok((b, format!("input.{ext}")));
        }
        let p = PathBuf::from(r.strip_prefix("file://").unwrap_or(r));
        let real = within(&p, roots).map_err(|d| match d {
            Denied::Missing => format!("找不到图片 {}", p.display()),
            Denied::Outside => format!("{} 不在媒体、收件或工作目录内，拒绝读取", p.display()),
        })?;
        let b = tokio::fs::read(&real).await.map_err(|e| format!("读取 {} 失败：{e}", p.display()))?;
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("input.png").to_owned();
        Ok((b, name))
    }

    async fn run(&self, args: &Value) -> Result<ToolOutput, String> {
        let (c, p) = self.host.active("image", "openai_images")?;
        let prompt = args.get("prompt").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or("缺少 prompt")?;
        let base = p.req("base_url")?.trim_end_matches('/').to_owned();
        let key = p.secret(&c, "key")?;
        let model = p.req("model")?.to_owned();
        let quality = args.get("quality").and_then(Value::as_str).or(p.str("quality")).unwrap_or("medium").to_owned();
        let aspect = args.get("aspect_ratio").and_then(Value::as_str).unwrap_or("square");
        let (size, want_ratio) = size_of(aspect);
        let n = args.get("n").and_then(Value::as_u64).unwrap_or(1).clamp(1, 4);
        let timeout = Duration::from_secs(p.int("timeout_s", 180) as u64);
        let inputs: Vec<String> = args
            .get("input_images")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let mask = args.get("mask").and_then(Value::as_str);
        if mask.is_some() && inputs.is_empty() {
            return Err("mask 需要同时提供 input_images".into());
        }

        // 本地输入图允许的目录：媒体目录（含默认收件目录）、QQ 收件目录、shell 工作目录
        let roots: Vec<&Path> = [Some(c.tools.media_dir.as_path()), c.qq.as_ref().map(|q| q.inbox_dir.as_path()), c.tools.shell.workdir.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        // 输入图只读一次；multipart 表单不可复用，重试时按这些字节重建
        let mut images = Vec::new();
        for r in &inputs {
            images.push(self.load_image(r, &roots).await?);
        }
        let mask = match mask {
            Some(m) => Some(self.load_image(m, &roots).await?),
            None => None,
        };
        let send = || {
            if images.is_empty() {
                let body = json!({"model": model, "prompt": prompt, "size": size, "n": n, "quality": quality});
                self.host.http.post(format!("{base}/images/generations")).bearer_auth(key.expose()).timeout(timeout).json(&body).send()
            } else {
                let mut form = reqwest::multipart::Form::new()
                    .text("model", model.clone())
                    .text("prompt", prompt.to_owned())
                    .text("size", size)
                    .text("n", n.to_string())
                    .text("quality", quality.clone());
                let field = if images.len() == 1 { "image" } else { "image[]" };
                for (b, name) in &images {
                    form = form.part(field, reqwest::multipart::Part::bytes(b.clone()).file_name(name.clone()));
                }
                if let Some((b, name)) = &mask {
                    form = form.part("mask", reqwest::multipart::Part::bytes(b.clone()).file_name(name.clone()));
                }
                self.host.http.post(format!("{base}/images/edits")).bearer_auth(key.expose()).timeout(timeout).multipart(form).send()
            }
        };
        let mut retried = false;
        let resp = loop {
            // 超时与连接错误不重试：生成本身就要几十秒，重试会让等待翻倍
            let resp = send()
                .await
                .map_err(|e| if e.is_timeout() { format!("生图超时（{} 秒）", timeout.as_secs()) } else { format!("生图请求失败：{e}") })?;
            let status = resp.status();
            if !retried && (status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS) {
                retried = true;
                tracing::warn!(provider = %p.name, %status, "生图接口暂时失败，稍后重试一次");
                tokio::time::sleep(RETRY_WAIT).await;
                continue;
            }
            break resp;
        };
        let status = resp.status();
        let text = String::from_utf8_lossy(&read_capped(resp, RESPONSE_LIMIT).await.map_err(|e| format!("生图接口{e}"))?).into_owned();
        let v: Value = serde_json::from_str(&text).map_err(|_| format!("生图接口返回无法解析（HTTP {status}）：{}", text.chars().take(300).collect::<String>()))?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let msg = err.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| err.to_string());
            return Err(format!("生图失败（HTTP {status}）：{msg}"));
        }
        if !status.is_success() {
            return Err(format!("生图失败（HTTP {status}）：{}", text.chars().take(300).collect::<String>()));
        }
        let data = v.get("data").and_then(Value::as_array).filter(|d| !d.is_empty()).ok_or("生图接口没有返回图片")?;
        let media_dir = c.tools.media_dir.clone();
        let mut paths = Vec::new();
        let mut notes = Vec::new();
        for item in data {
            let bytes = if let Some(b64) = item.get("b64_json").and_then(Value::as_str) {
                base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("图片解码失败：{e}"))?
            } else if let Some(url) = item.get("url").and_then(Value::as_str) {
                self.download(url).await.map_err(|e| format!("下载生成的图片失败：{e}"))?
            } else {
                continue;
            };
            // 识别不出图片格式（如错误页）时报错，不把它当 PNG 发出去
            let (ext, w, h) = image_info(&bytes).ok_or("生图接口返回的不是可识别的图片")?;
            if w > 0 && h > 0 && ((w as f64 / h as f64) - want_ratio).abs() > 0.05 {
                notes.push(format!("实际尺寸 {w}x{h} 与请求的 {size} 比例不符"));
            }
            paths.push(save(&media_dir, "image", ext, &bytes).await.map_err(|e| format!("保存图片失败：{e}"))?);
        }
        if paths.is_empty() {
            return Err("生图接口返回的数据里没有图片".into());
        }
        let mut msg = format!(
            "已生成 {} 张图（提供方 {}，模型 {model}，质量 {quality}，{size}），会随回复发出。",
            paths.len(),
            p.name
        );
        if !notes.is_empty() {
            msg.push_str(&format!("注意：{}。", notes.join("；")));
        }
        Ok(ToolOutput { text: msg, is_error: false, media: paths, ..Default::default() })
    }
}

#[async_trait]
impl Tool for ImageGenerate {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(&self, _ctx: ToolCtx, args: Value) -> ToolOutput {
        self.run(&args).await.unwrap_or_else(ToolOutput::err)
    }
}
