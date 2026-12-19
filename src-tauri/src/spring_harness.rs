//! spring-harness 后端桥接（8080）：ReAct Agent SSE / info / models。

use serde::Serialize;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::ipc::Channel;

use crate::resolve::{
    base_or, spawn_task, split_frame, urlencode, StreamEvent, DEFAULT_SPRING_BASE,
};

/// 转发给前端的 spring-harness SSE 事件（ReAct Agent 流式协议）。
#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SpringEvent {
    Thinking { text: String },
    Tool { call: serde_json::Value },
    Delta { text: String },
    Done,
    Error { message: String },
}

impl StreamEvent for SpringEvent {
    fn error_event(message: String) -> Self {
        SpringEvent::Error { message }
    }
    /// spring ReAct SSE：帧内只有 `data: <json>`，json 带 `type` 字段。
    fn parse(frame: &str) -> Option<Self> {
        let (_event, data) = split_frame(frame);
        if data.is_empty() {
            return None;
        }
        let json: serde_json::Value = serde_json::from_str(&data).ok()?;
        let ty = json.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "thinking" => {
                let step = json.get("step").and_then(|s| s.as_str()).unwrap_or("");
                let content = json.get("content").and_then(|c| c.as_str()).unwrap_or("");
                let text = if !step.is_empty() { step } else { content };
                if text.is_empty() {
                    None
                } else {
                    Some(SpringEvent::Thinking {
                        text: text.to_string(),
                    })
                }
            }
            "tool" => {
                let raw = json.get("toolCall").and_then(|t| t.as_str()).unwrap_or("");
                if raw.is_empty() {
                    None
                } else {
                    let call = serde_json::from_str::<serde_json::Value>(raw)
                        .unwrap_or(serde_json::Value::String(raw.to_string()));
                    Some(SpringEvent::Tool { call })
                }
            }
            "answer" => {
                let content = json.get("content").and_then(|c| c.as_str()).unwrap_or("");
                if content.is_empty() {
                    None
                } else {
                    Some(SpringEvent::Delta {
                        text: content.to_string(),
                    })
                }
            }
            "done" => Some(SpringEvent::Done),
            "error" => Some(SpringEvent::Error {
                message: json
                    .get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or("spring-harness 未知错误")
                    .to_string(),
            }),
            _ => None,
        }
    }
}

/// 调 spring-harness ReAct Agent SSE（`GET /chat/agent/react/stream`）。
/// `token` 非空时附加 `Authorization: Bearer <token>`（默认本地 127.0.0.1 无需认证）。
#[tauri::command]
pub async fn spring_chat(
    win: String,
    base: String,
    message: String,
    model: String,
    token: String,
    on_event: Channel<SpringEvent>,
) -> Result<(), String> {
    if message.trim().is_empty() {
        return Err("消息不能为空".into());
    }
    let base = base_or(&base, DEFAULT_SPRING_BASE);
    let url = format!(
        "{base}/chat/agent/react/stream?message={}&model={}",
        urlencode(&message),
        urlencode(&model)
    );
    let token = token.trim().to_string();
    spawn_task(win, on_event, move || {
        let client = reqwest::Client::new();
        async move {
            let mut req = client.get(&url);
            if !token.is_empty() {
                req = req.bearer_auth(&token);
            }
            req.send()
                .await
                .map_err(|e| format!("请求 spring-harness 失败: {e}"))
        }
    })
}

/// 端口上不是 spring-harness（`/info`、`/models` 返回 404/405）时的退避窗口：
/// 说明该端口被别的服务占用，5 分钟内不再重复打扰对端。
const ABSENT_BACKOFF: Duration = Duration::from_secs(300);

fn absent_gate() -> &'static Mutex<Option<std::time::Instant>> {
    static GATE: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}

/// 退避期内直接返回 Err：探活失败是已知事实，没必要每次轮询都往别人端口上打一遍 404。
fn gate_check() -> Option<String> {
    let mut gate = absent_gate().lock().ok()?;
    let now = std::time::Instant::now();
    match *gate {
        Some(until) if now < until => Some(format!(
            "spring 接口未就绪（端口上是别的服务，退避中，约 {}s 后重试）",
            until.saturating_duration_since(now).as_secs()
        )),
        Some(_) => {
            *gate = None;
            None
        }
        None => None,
    }
}

/// 记录探测结果：404/405 视为「端口上不是 spring-harness」，4xx-鉴权之外的其它状态不动退避窗口。
fn gate_note(status: reqwest::StatusCode) {
    let Ok(mut gate) = absent_gate().lock() else {
        return;
    };
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
    {
        *gate = Some(std::time::Instant::now() + ABSENT_BACKOFF);
    } else if status.is_success() {
        *gate = None;
    }
}

/// 拉取 spring-harness 运行状态（`GET /info`：工具/MCP/Knowledge/模型计数）。
/// `token` 非空时附加 `Authorization: Bearer <token>`。
#[tauri::command]
pub async fn spring_info(base: String, token: String) -> Result<serde_json::Value, String> {
    let base = base_or(&base, DEFAULT_SPRING_BASE);
    let token = token.trim().to_string();
    if let Some(msg) = gate_check() {
        return Err(msg);
    }
    let mut req = reqwest::Client::new().get(format!("{base}/info"));
    if !token.is_empty() {
        req = req.bearer_auth(&token);
    }
    let resp = req
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("请求 spring 状态失败: {e}"))?;
    let status = resp.status();
    gate_note(status);
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        serde_json::from_str(&text).map_err(|e| format!("解析 spring 状态失败: {e}"))
    } else {
        Err(format!("spring 状态接口失败 ({status})：{text}"))
    }
}

/// 拉取 spring-harness 可用模型列表（`GET /models`，enabled 项）。
/// `token` 非空时附加 `Authorization: Bearer <token>`。
#[tauri::command]
pub async fn spring_models(base: String, token: String) -> Result<Vec<serde_json::Value>, String> {
    let base = base_or(&base, DEFAULT_SPRING_BASE);
    let token = token.trim().to_string();
    if let Some(msg) = gate_check() {
        return Err(msg);
    }
    let mut req = reqwest::Client::new().get(format!("{base}/models"));
    if !token.is_empty() {
        req = req.bearer_auth(&token);
    }
    let resp = req
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("请求模型列表失败: {e}"))?;
    let status = resp.status();
    gate_note(status);
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        serde_json::from_str(&text).map_err(|e| format!("解析模型列表失败: {e}"))
    } else {
        Err(format!("模型列表接口失败 ({status})：{text}"))
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    /// 404/405 说明端口上不是 spring-harness：立刻进入退避，且成功后立刻解封。
    #[test]
    fn absent_gate_arms_on_404_and_clears_on_success() {
        *absent_gate().lock().unwrap() = None;
        assert!(gate_check().is_none());
        gate_note(reqwest::StatusCode::NOT_FOUND);
        assert!(gate_check().is_some(), "404 之后应进入退避");
        gate_note(reqwest::StatusCode::METHOD_NOT_ALLOWED);
        assert!(gate_check().is_some(), "405 也应维持退避");
        gate_note(reqwest::StatusCode::OK);
        assert!(gate_check().is_none(), "成功一次应立即解封");
        gate_note(reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            gate_check().is_none(),
            "鉴权失败说明对端确实是 spring-harness，不退避"
        );
    }
}
