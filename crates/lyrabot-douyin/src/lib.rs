//! 抖音外部服务接入（docs/06-tools-plugins.md 第 3 节）：连接 lyrabot-douyin 的 Unix socket。
//!
//! 与 Hermes 插件的差异：
//! - 公开发布不再由模型调用：用户在 QQ 发送“确认发布”（只有一个待发布预览时）或“确认发布 <plan_id>”后，
//!   运行时经 [`Douyin::intercept`] 直接提交发布，
//!   并跟进任务状态；需要短信验证时自动请求发码，用户回复的六位数字同样由程序接收，不进入模型、工具参数或会话记录。
//! - 只在存在发码窗口时拦截六位数字，其余时候数字消息照常交给主对话角色。
//!
//! 其余校验、净化与封面规则与插件一致。

mod client;
mod covers;
pub mod sanitize;
mod tools;

pub use client::Client;
pub use tools::{DouyinContent, DouyinLogin, DouyinVerification};

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IMAGE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_IMAGES: usize = 20;
const VERIFY_TTL: Duration = Duration::from_secs(5 * 60);
const VERIFY_COOLDOWN: Duration = Duration::from_secs(60);
/// 发布后跟进任务状态的最长时间与间隔
const PUBLISH_FOLLOW: Duration = Duration::from_secs(180);
const POLL_EVERY: Duration = Duration::from_secs(2);

pub struct InboundImage {
    pub id: String,
    pub path: PathBuf,
    pub at: Instant,
    pub received: String,
    pub ordinal: usize,
}

#[derive(Debug, Clone)]
struct Binding {
    job_id: String,
    requested_at: Instant,
    expires_at: Instant,
    requesting: bool,
    sms_ready: bool,
    processing: bool,
}

/// 程序接管消息后的后台结果。
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// 直接发给用户的固定回执
    pub user_notice: Option<String>,
    /// 交给主对话角色的系统消息（〔〕包裹），让其知道发生了什么
    pub persona_note: Option<String>,
}

pub type Work = Pin<Box<dyn Future<Output = Outcome> + Send>>;

pub enum Intercept {
    /// 不相关，照常交给主对话角色
    Pass,
    /// 程序已接管：`notice` 立即发给用户，`work` 在后台执行
    Handled { notice: String, work: Option<Work> },
}

pub struct Douyin {
    pub(crate) client: Client,
    pub(crate) cache_dir: PathBuf,
    pub(crate) saved_root: PathBuf,
    pub(crate) images: Mutex<VecDeque<InboundImage>>,
    binding: Mutex<Option<Binding>>,
}

fn hex_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

impl Douyin {
    pub fn new(cfg: &lyrabot_config::DouyinConfig) -> Arc<Self> {
        Arc::new(Self {
            client: Client::new(cfg.socket.clone()),
            cache_dir: cfg.cache_dir.clone(),
            saved_root: cfg.saved_covers_dir.clone(),
            images: Mutex::new(VecDeque::new()),
            binding: Mutex::new(None),
        })
    }

    /// 入站消息前置检查（在命令解析与模型之前调用）。`images` 为本条消息已落盘的图片。
    pub fn intercept(self: &Arc<Self>, text: &str, images: &[PathBuf]) -> Intercept {
        self.observe_images(images);
        let t = text.trim();
        if let Some(token) = sanitize::confirm_token(t) {
            let me = self.clone();
            let token = token.to_owned();
            return Intercept::Handled {
                notice: "收到发布确认，程序正在直接提交，结果出来后告诉你。".into(),
                work: Some(Box::pin(async move { me.publish(token).await })),
            };
        }
        if sanitize::is_bare_confirm(t) {
            let me = self.clone();
            return Intercept::Handled {
                notice: "收到发布确认，正在查找待发布的预览；只有一个时直接提交，结果出来后告诉你。".into(),
                work: Some(Box::pin(async move { me.publish_only_staged().await })),
            };
        }
        if let Some(code) = sanitize::sms_code(t) {
            return self.on_sms(code.to_owned());
        }
        Intercept::Pass
    }

    fn observe_images(&self, images: &[PathBuf]) {
        if images.is_empty() {
            return;
        }
        let mut list = self.images.lock().expect("images 锁中毒");
        let now = Instant::now();
        list.retain(|i| now.duration_since(i.at) < IMAGE_TTL);
        let received = jiff::Timestamp::now().to_string();
        for (n, p) in images.iter().enumerate() {
            let ok = p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"));
            if ok {
                list.push_back(InboundImage { id: hex_id(), path: p.clone(), at: now, received: received.clone(), ordinal: n + 1 });
            }
        }
        while list.len() > MAX_IMAGES {
            list.pop_front();
        }
    }

    /// 最近收到的图片候选（新的在前）。
    pub(crate) fn cover_candidates(&self) -> Vec<Value> {
        let mut list = self.images.lock().expect("images 锁中毒");
        let now = Instant::now();
        list.retain(|i| now.duration_since(i.at) < IMAGE_TTL && i.path.is_file());
        list.iter().rev().map(|i| json!({"image_id": i.id, "received_at": i.received, "ordinal": i.ordinal})).collect()
    }

    pub(crate) fn registered_image(&self, id: &str) -> Option<PathBuf> {
        let list = self.images.lock().expect("images 锁中毒");
        list.iter().find(|i| i.id == id && Instant::now().duration_since(i.at) < IMAGE_TTL).map(|i| i.path.clone())
    }

    /// 请求发送短信验证码，建立收码窗口（douyin_verification 工具与发布流程共用）。
    pub async fn request_sms(&self, job_id: &str) -> Result<Value, String> {
        {
            let mut b = self.binding.lock().expect("binding 锁中毒");
            let now = Instant::now();
            if let Some(p) = b.as_ref() {
                if p.requesting || p.processing {
                    return Err("当前短信验证请求仍在处理中，不要重复发送或提交。".into());
                }
                if p.job_id == job_id && now.duration_since(p.requested_at) < VERIFY_COOLDOWN {
                    return if p.sms_ready && p.expires_at > now {
                        Ok(json!({"ok": true, "state": "ready", "message": "刚刚已请求短信验证码；请直接回复最新六位数字，不要反复请求发送。"}))
                    } else {
                        Err("上次发码未确认或收码窗口已失效；请先查询原任务，稍后再请求。".into())
                    };
                }
            }
            *b = Some(Binding { job_id: job_id.to_owned(), requested_at: now, expires_at: now + VERIFY_TTL, requesting: true, sms_ready: false, processing: false });
        }
        // 请求期间外层可能被取消（future 被丢弃），守卫保证 requesting 状态不会永久残留
        let mut guard = RequestingGuard { binding: &self.binding, job_id, armed: true };
        let res = self.client.content(json!({"action": "verification_request_sms", "job_id": job_id})).await;
        guard.armed = false;
        let mut b = self.binding.lock().expect("binding 锁中毒");
        match res {
            Ok(v) if v["state"] == "ready" && v.pointer("/job/job_id").and_then(Value::as_str) == Some(job_id) => {
                if let Some(p) = b.as_mut().filter(|p| p.job_id == job_id) {
                    p.requesting = false;
                    p.sms_ready = true;
                }
                Ok(json!({"ok": true, "state": "ready", "message": "已请求发送短信。请在 QQ 私聊直接键入纯文本六位数字（不加前缀、不用语音或图片），程序会代填并点击验证；验证码不会进入模型或会话记录。尚未确认发布成功。"}))
            }
            Ok(v) => {
                *b = None;
                let state = v["state"].as_str().unwrap_or("unknown");
                let msg = v["message"].as_str().unwrap_or_default();
                Err(format!("发码未就绪（状态 {state}）：{msg}；未自动重试，请先查询原任务。"))
            }
            Err(e) => {
                *b = None;
                Err(format!("短信验证服务暂不可用：{e}；未自动重试，也未重新提交作品。"))
            }
        }
    }

    fn on_sms(self: &Arc<Self>, code: String) -> Intercept {
        let job_id = {
            let mut b = self.binding.lock().expect("binding 锁中毒");
            let Some(p) = b.as_mut() else { return Intercept::Pass };
            if p.processing {
                return Intercept::Handled { notice: "验证码正在处理中，请先不要重复发送。".into(), work: None };
            }
            if !p.sms_ready || p.expires_at <= Instant::now() {
                return Intercept::Handled { notice: "现在没有可用的发布收码窗口，这串数字没有进入对话；需要的话可查询原发布任务。".into(), work: None };
            }
            p.processing = true;
            p.job_id.clone()
        };
        let me = self.clone();
        Intercept::Handled {
            notice: "已安全接收本次发布验证码，正在处理原任务，不会重新上传或重复发布。".into(),
            work: Some(Box::pin(async move { me.submit_code(job_id, code).await })),
        }
    }

    async fn submit_code(&self, job_id: String, code: String) -> Outcome {
        let res = self.client.content(json!({"action": "verification_submit", "job_id": job_id, "code": code})).await;
        drop(code);
        let mut finished = false;
        let mut retention = None;
        let text = match res {
            Ok(v) if v["verification_submitted"] == true => {
                let last = self.follow_job(&job_id, Duration::from_secs(20)).await.unwrap_or(v);
                match last["state"].as_str() {
                    Some("published") => {
                        finished = true;
                        retention = Some(self.after_published(&last));
                        "验证码验证后，平台已确认提交发布。后续审核状态以抖音为准。"
                    }
                    Some("needs_attention" | "unavailable" | "page_error") => "短信验证未通过或页面已失效；未重新上传、未再次点击发布。请查询原任务后再处理。",
                    _ => "验证码已提交验证，尚未取得发布成功回执；请查询原发布任务，不要重新上传或重复发布。",
                }
            }
            Ok(v) if matches!(v["state"].as_str(), Some("needs_attention" | "unavailable" | "page_error")) => "短信验证未通过或页面已失效；未重新上传、未再次点击发布。",
            _ => "验证码处理未确认完成；请查询原发布任务，不要重复发布或重新上传。",
        };
        {
            let mut b = self.binding.lock().expect("binding 锁中毒");
            if b.as_ref().is_some_and(|p| p.job_id == job_id) {
                if finished {
                    *b = None;
                } else if let Some(p) = b.as_mut() {
                    p.processing = false;
                }
            }
        }
        let note = match retention {
            Some(r) => format!("〔抖音短信验证（任务 {job_id}）：{text}收尾：{r}〕"),
            None => format!("〔抖音短信验证（任务 {job_id}）：{text}〕"),
        };
        Outcome { user_notice: Some(text.into()), persona_note: Some(note) }
    }

    /// 发布确认后的本机收尾：删除制作目录里该期的封面成品（属 lyrabot 用户，抖音服务无权删除），
    /// 并汇总服务端收尾结果。返回给主对话角色的说明，明确不再需要任何人手动清理。
    fn after_published(&self, last: &Value) -> String {
        let retention = last.pointer("/job/retention");
        let service = match retention.and_then(|r| r["state"].as_str()) {
            Some("done") => match retention.and_then(|r| r["covers_kept_for"].as_array()).filter(|a| !a.is_empty()) {
                Some(kept) => {
                    let names: Vec<&str> = kept.iter().filter_map(Value::as_str).collect();
                    format!("服务已归档清单、删除原片；该期封面仍被 {} 的配对引用，暂时保留", names.join("、"))
                }
                None => "服务已归档清单、删除原片和该期封面".to_owned(),
            },
            Some("failed") => retention.and_then(|r| r["message"].as_str()).unwrap_or("服务自动收尾未完成，请人工核对").to_owned(),
            _ => "服务没有回报收尾结果，请让运维专员按保留策略核对".to_owned(),
        };
        let local = match last.pointer("/job/release_id").and_then(Value::as_str).filter(|r| sanitize::is_release_id(r)) {
            Some(release) => match remove_saved_covers(&self.saved_root, release) {
                Ok(true) => "制作目录里该期的封面成品已删除".to_owned(),
                Ok(false) => "制作目录里没有该期的封面成品".to_owned(),
                Err(e) => {
                    tracing::warn!(error = %e, release, "删除制作目录中的封面成品失败");
                    "制作目录里该期的封面成品没删掉，请让运维专员核对".to_owned()
                }
            },
            None => "没拿到作品编号，制作目录未清理".to_owned(),
        };
        format!("{service}；{local}。预览小图由媒体清理在 24 小时后回收（仍待发送的会保留），不要再让专员手动删除任何发布相关文件。")
    }

    /// 跟进任务直到离开 in_progress 或超时；返回最后一次查询结果。
    async fn follow_job(&self, job_id: &str, max: Duration) -> Option<Value> {
        let deadline = Instant::now() + max;
        let mut last = None;
        while Instant::now() < deadline {
            match self.client.content(json!({"action": "job", "job_id": job_id})).await {
                Ok(v) => {
                    let done = v["state"] != "in_progress";
                    last = Some(v);
                    if done {
                        break;
                    }
                }
                Err(e) => tracing::warn!(error = %e, "查询抖音任务失败"),
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
        last
    }

    /// 用户只发“确认发布”：确认窗口内恰好一个待发布预览时直接提交；没有或多于一个时不提交，说明原因。
    async fn publish_only_staged(&self) -> Outcome {
        let plans = match self.client.content(json!({"action": "staged"})).await {
            Ok(v) => client::staged_plans(&v),
            Err(e) => {
                tracing::warn!(error = %e, "查询待发布预览失败");
                return refuse_bare_confirm(
                    "查不到待发布的预览（抖音服务暂时没有响应），这次没有提交任何内容。稍后再发一次“确认发布”就行。",
                    format!("查询待发布预览失败（{e}），没有提交"),
                );
            }
        };
        match pick_only_staged(&plans) {
            Ok(token) => self.publish(token.to_owned()).await,
            Err(refused) => refused,
        }
    }

    /// 用户确认后直接提交发布，并跟进到结果或需要短信验证。
    async fn publish(&self, token: String) -> Outcome {
        let res = match self.client.content(json!({"action": "publish", "token": token})).await {
            Ok(v) => v,
            Err(e) => {
                return Outcome {
                    user_notice: None,
                    persona_note: Some(format!("〔抖音发布：提交计划 {token} 时服务不可用或响应无效（{e}）。操作结果未知，请先查询任务状态，不要重复提交。〕")),
                };
            }
        };
        let job_id = res.pointer("/job/job_id").and_then(Value::as_str).map(str::to_owned);
        let mut last = res.clone();
        if let (Some(j), "in_progress") = (&job_id, res["state"].as_str().unwrap_or_default())
            && let Some(v) = self.follow_job(j, PUBLISH_FOLLOW).await
        {
            last = v;
        }
        let state = last["state"].as_str().unwrap_or("unknown");
        let msg = last["message"].as_str().unwrap_or_default();
        let job = job_id.clone().unwrap_or_else(|| "?".into());
        let note = match state {
            "verification_required" if job_id.is_some() => match self.request_sms(&job).await {
                Ok(_) => format!("〔抖音发布：计划 {token} 已提交（任务 {job}），平台要求短信验证，程序已请求发码。请提醒对方直接回复六位验证码。平台说明：{msg}〕"),
                Err(e) => format!("〔抖音发布：任务 {job} 需要短信验证，但请求发码失败：{e}〕"),
            },
            "published" => format!("〔抖音发布：计划 {token} 已确认提交发布（任务 {job}）。后续审核以抖音为准。平台说明：{msg}。收尾：{}〕", self.after_published(&last)),
            "in_progress" => format!("〔抖音发布：任务 {job} 仍在进行中（已跟进 3 分钟）。对方问起时让创作专员查询该任务。平台说明：{msg}〕"),
            _ => format!("〔抖音发布：计划 {token} 当前状态 {state}（任务 {job}）。平台说明：{msg}。不要自动重试，需要时让创作专员按恢复指引处理。〕"),
        };
        Outcome { user_notice: None, persona_note: Some(note) }
    }
}

/// 从待发布预览（计划号, 作品编号）里挑出唯一的那个；没有或多于一个时返回拒绝提交的结果。
fn pick_only_staged(plans: &[(String, String)]) -> Result<&str, Outcome> {
    match plans {
        [(token, _)] => Ok(token),
        [] => Err(refuse_bare_confirm(
            "现在没有待发布的预览：预览就绪后只保留 15 分钟，可能已经过期或还没生成好。这次没有提交任何内容，需要的话先重新生成预览。",
            "没有仍在确认窗口内的预览，没有提交".to_owned(),
        )),
        many => {
            let list: Vec<String> = many.iter().map(|(token, release)| format!("{release}：确认发布 {token}")).collect();
            Err(refuse_bare_confirm(
                &format!("现在有 {} 个待发布的预览，为免发错这次没有提交。请发送对应的一条：\n{}", many.len(), list.join("\n")),
                format!("有 {} 个待发布预览，等对方指定计划号，没有提交", many.len()),
            ))
        }
    }
}

/// 只发“确认发布”但没有提交时的结果：直接告诉用户原因，并让主对话角色知道（不要替用户重新提交）。
fn refuse_bare_confirm(user: &str, why: String) -> Outcome {
    Outcome { user_notice: Some(user.to_owned()), persona_note: Some(format!("〔抖音发布：对方只发了“确认发布”，{why}。程序已直接告诉对方原因，不要自行提交发布。〕")) }
}

/// 删除 `saved_root/<release>/`；不存在返回 false。不跟随符号链接，编号须先经 `is_release_id` 校验。
fn remove_saved_covers(saved_root: &std::path::Path, release: &str) -> std::io::Result<bool> {
    let dir = saved_root.join(release);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(m) if !m.is_dir() => Err(std::io::Error::other("该期路径不是目录")),
        Ok(_) => std::fs::remove_dir_all(&dir).map(|()| true),
    }
}

/// `request_sms` 的取消守卫：未解除就被丢弃时清掉仍处于 requesting 的同一任务绑定。
struct RequestingGuard<'a> {
    binding: &'a std::sync::Mutex<Option<Binding>>,
    job_id: &'a str,
    armed: bool,
}

impl Drop for RequestingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut b) = self.binding.lock()
            && b.as_ref().is_some_and(|p| p.requesting && p.job_id == self.job_id)
        {
            *b = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dy(tag: &str) -> (Arc<Douyin>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lyrabot-dy-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = Douyin::new(&lyrabot_config::DouyinConfig { socket: dir.join("no.sock"), saved_covers_dir: dir.join("saved"), cache_dir: dir.join("cache") });
        (d, dir)
    }

    #[test]
    fn bare_confirm_publishes_only_a_single_preview() {
        let a = ("a".repeat(32), "ep07".to_owned());
        let b = ("b".repeat(32), "ep08".to_owned());
        assert_eq!(pick_only_staged(std::slice::from_ref(&a)).ok(), Some(a.0.as_str()), "恰好一个：提交它");
        // 没有：不提交，直接告诉用户，也让主对话角色知道
        let none = pick_only_staged(&[]).unwrap_err();
        assert!(none.user_notice.as_deref().is_some_and(|n| n.contains("没有待发布的预览") && n.contains("没有提交")));
        assert!(none.persona_note.as_deref().is_some_and(|n| n.contains("不要自行提交")));
        // 多个：不提交，列出每个作品对应的完整口令
        let many = pick_only_staged(&[a.clone(), b.clone()]).unwrap_err();
        let n = many.user_notice.unwrap();
        assert!(n.contains("2 个") && n.contains(&format!("ep07：确认发布 {}", a.0)) && n.contains(&format!("ep08：确认发布 {}", b.0)), "{n}");
    }

    #[tokio::test]
    async fn bare_confirm_does_not_publish_when_service_is_down() {
        let (d, dir) = dy("bare-down");
        let out = d.publish_only_staged().await;
        assert!(out.user_notice.as_deref().is_some_and(|n| n.contains("没有提交")), "{:?}", out.user_notice);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn intercept_rules() {
        let (d, dir) = dy("intercept");
        assert!(matches!(d.intercept("晚上吃什么", &[]), Intercept::Pass));
        // 没有发码窗口时，六位数字照常交给主对话角色
        assert!(matches!(d.intercept("123456", &[]), Intercept::Pass));
        match d.intercept("确认发布 abcdefghijklmnopqrstuvwxyz012-_9", &[]) {
            Intercept::Handled { notice, work } => assert!(notice.contains("发布确认") && work.is_some()),
            Intercept::Pass => panic!("确认发布应被程序接管"),
        }
        assert!(matches!(d.intercept("确认发布 短", &[]), Intercept::Pass));
        // 只发“确认发布”也由程序接管（查找唯一预览）；带别的字的照常交给主对话角色
        match d.intercept("  确认发布 ", &[]) {
            Intercept::Handled { notice, work } => assert!(notice.contains("查找待发布的预览") && work.is_some()),
            Intercept::Pass => panic!("只发确认发布应被程序接管"),
        }
        assert!(matches!(d.intercept("确认发布吧", &[]), Intercept::Pass));
        // 有窗口但未就绪：拦截且不执行
        *d.binding.lock().unwrap() = Some(Binding {
            job_id: "j".into(), requested_at: Instant::now(), expires_at: Instant::now() + VERIFY_TTL,
            requesting: false, sms_ready: false, processing: false,
        });
        assert!(matches!(d.intercept("654321", &[]), Intercept::Handled { work: None, .. }));
        d.binding.lock().unwrap().as_mut().unwrap().sms_ready = true;
        assert!(matches!(d.intercept("654321", &[]), Intercept::Handled { work: Some(_), .. }));
        assert!(d.binding.lock().unwrap().as_ref().unwrap().processing, "接管后进入处理中，防止重复提交");
        assert!(matches!(d.intercept("111111", &[]), Intercept::Handled { work: None, .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_cleans_saved_covers_and_reports_retention() {
        let (d, dir) = dy("published");
        let ep = d.saved_root.join("ep07");
        std::fs::create_dir_all(&ep).unwrap();
        std::fs::write(ep.join("ep07_4x3.png"), b"x").unwrap();
        let note = d.after_published(&json!({"state": "published", "job": {"release_id": "ep07", "retention": {"state": "done", "covers_kept_for": []}}}));
        assert!(!ep.exists(), "发布确认后制作目录里该期的封面成品应删除");
        assert!(note.contains("删除原片和该期封面") && note.contains("不要再让专员手动删除"), "{note}");

        // 服务端收尾失败与被引用保留都要如实转告
        let note = d.after_published(&json!({"job": {"release_id": "ep07", "retention": {"state": "failed", "message": "自动收尾未完成（发布清单目录已存在，不覆盖）"}}}));
        assert!(note.contains("发布清单目录已存在"), "{note}");
        let note = d.after_published(&json!({"job": {"release_id": "ep07", "retention": {"state": "done", "covers_kept_for": ["ep08"]}}}));
        assert!(note.contains("ep08") && note.contains("暂时保留"), "{note}");

        // 非法编号不拼路径，制作目录根本身不受影响
        std::fs::write(d.saved_root.join("keep.txt"), b"x").unwrap();
        let note = d.after_published(&json!({"job": {"release_id": "../saved"}}));
        assert!(note.contains("没拿到作品编号") && d.saved_root.join("keep.txt").exists(), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inbound_image_registry() {
        let (d, lib_dir) = dy("images");
        let dir = std::env::temp_dir().join(format!("lyrabot-dy-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.jpg");
        std::fs::write(&a, b"x").unwrap();
        d.intercept("看这张", &[a.clone(), dir.join("b.txt")]);
        let c = d.cover_candidates();
        assert_eq!(c.len(), 1);
        let id = c[0]["image_id"].as_str().unwrap();
        assert_eq!(d.registered_image(id), Some(a));
        assert_eq!(d.registered_image("0".repeat(32).as_str()), None);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&lib_dir);
    }
}

/// 经真实 Unix socket 与假抖音服务往返（只在 Linux 上编译运行；Windows 本机交叉编译后在 WSL 里执行）。
#[cfg(all(test, unix))]
pub(crate) mod service_tests {
    use super::*;
    use std::sync::Mutex;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    pub(crate) type Responder = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

    /// 假服务：每个连接读一行请求，按 `request.action` 回一行 JSON，并记下收到的 request。
    pub(crate) fn fake_service(tag: &str, respond: Responder) -> (Arc<Douyin>, Arc<Mutex<Vec<Value>>>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lyrabot-dysvc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (r, mut w) = stream.into_split();
                let mut line = String::new();
                BufReader::new(r).read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(req["request"].clone());
                let mut out = serde_json::to_vec(&respond(&req["request"])).unwrap();
                out.push(b'\n');
                w.write_all(&out).await.unwrap();
            }
        });
        let d = Douyin::new(&lyrabot_config::DouyinConfig { socket: sock, saved_covers_dir: dir.join("saved"), cache_dir: dir.join("cache") });
        (d, seen, dir)
    }

    pub(crate) fn actions(seen: &Mutex<Vec<Value>>) -> Vec<String> {
        seen.lock().unwrap().iter().map(|r| r["action"].as_str().unwrap_or_default().to_owned()).collect()
    }

    async fn run(i: Intercept) -> (String, Outcome) {
        match i {
            Intercept::Handled { notice, work: Some(w) } => (notice, w.await),
            _ => panic!("应被程序接管并在后台执行"),
        }
    }

    const JOB: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn bare_confirm_publishes_the_only_preview_and_cleans_up() {
        let token = "A".repeat(31) + "-";
        let t = token.clone();
        let (d, seen, dir) = fake_service("one", Arc::new(move |r: &Value| match r["action"].as_str() {
            Some("staged") => json!({"ok": true, "state": "ready", "message": "x", "staged": [{"plan_id": t, "release_id": "ep07"}]}),
            Some("publish") => json!({"ok": true, "state": "in_progress", "message": "提交中", "job": {"job_id": JOB, "release_id": "ep07"}}),
            _ => json!({"ok": true, "state": "published", "message": "已发布", "job": {"job_id": JOB, "release_id": "ep07", "retention": {"state": "done"}}}),
        }));
        std::fs::create_dir_all(dir.join("saved/ep07")).unwrap();
        let (_, out) = run(d.intercept("确认发布", &[])).await;
        assert_eq!(actions(&seen), ["staged", "publish", "job"]);
        assert_eq!(seen.lock().unwrap()[1]["token"], token, "提交的正是唯一那个预览");
        let note = out.persona_note.unwrap();
        assert!(note.contains("已确认提交发布") && note.contains("删除原片和该期封面") && note.contains("封面成品已删除"), "{note}");
        assert!(!dir.join("saved/ep07").exists(), "制作目录里该期成品已清理");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn bare_confirm_with_several_previews_submits_nothing() {
        let (d, seen, dir) = fake_service("many", Arc::new(|_: &Value| {
            json!({"ok": true, "state": "ready", "message": "x", "staged": [{"plan_id": "a".repeat(32), "release_id": "ep07"}, {"plan_id": "b".repeat(32), "release_id": "ep08"}]})
        }));
        let (_, out) = run(d.intercept("确认发布", &[])).await;
        assert_eq!(actions(&seen), ["staged"], "不提交任何发布");
        assert!(out.user_notice.unwrap().contains(&format!("ep08：确认发布 {}", "b".repeat(32))));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn publish_with_sms_verification_never_leaks_the_code() {
        let token = "c".repeat(32);
        let (d, seen, dir) = fake_service("sms", Arc::new(|r: &Value| match r["action"].as_str() {
            Some("publish") => json!({"ok": true, "state": "verification_required", "message": "需要验证", "job": {"job_id": JOB, "release_id": "ep07"}}),
            Some("verification_request_sms") => json!({"ok": true, "state": "ready", "message": "已发码", "job": {"job_id": JOB}}),
            Some("verification_submit") => json!({"ok": true, "state": "in_progress", "message": "验证中", "verification_submitted": true}),
            _ => json!({"ok": true, "state": "published", "message": "已发布", "job": {"job_id": JOB, "release_id": "ep07", "retention": {"state": "done", "covers_kept_for": ["ep08"]}}}),
        }));
        // 无关的六位数字在发码前照常交给主对话角色
        assert!(matches!(d.intercept("123456", &[]), Intercept::Pass));
        let (_, out) = run(d.intercept(&format!("确认发布 {token}"), &[])).await;
        assert!(out.persona_note.unwrap().contains("程序已请求发码"));
        let (notice, out) = run(d.intercept(" 654321 ", &[])).await;
        assert!(notice.contains("已安全接收"));
        assert_eq!(actions(&seen), ["publish", "verification_request_sms", "verification_submit", "job"]);
        assert_eq!(seen.lock().unwrap()[2]["code"], "654321");
        let (user, note) = (out.user_notice.unwrap(), out.persona_note.unwrap());
        assert!(user.contains("已确认提交发布") && note.contains("仍被 ep08 的配对引用"), "{note}");
        assert!(!user.contains("654321") && !note.contains("654321"), "验证码不进入回执或主对话");
        // 发布完成后收码窗口关闭：再发数字照常交给主对话角色
        assert!(matches!(d.intercept("111111", &[]), Intercept::Pass));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn invalid_service_reply_is_reported_as_unknown_without_retry() {
        let token = "d".repeat(32);
        let (d, seen, dir) = fake_service("bad", Arc::new(|_: &Value| json!({"ok": true, "state": "published", "message": "x", "cookie": "y"})));
        let (_, out) = run(d.intercept(&format!("确认发布 {token}"), &[])).await;
        assert_eq!(actions(&seen), ["publish"], "写请求不重发");
        assert!(out.persona_note.unwrap().contains("操作结果未知"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
