//! 千问国际版对话：会员兼容通道
//! `POST https://api.qwen.ai/compatible-mode/v1/chat/completions`（原生 OpenAI 兼容 SSE）。
//!
//! 该通道是 Qwen 桌面端 / qwen-code CLI 实际使用的会员接口：
//! - 原生支持 OpenAI `messages` / `tools` / `tool_calls` / `reasoning_content`；
//! - 流式与非流式均可用（插件统一走上游 SSE，再按 OpenAI chunk 回给宿主）；
//! - 支持 `enable_thinking` 与 `reasoning_effort`（low/medium/high/xhigh）；
//! - 与网页端 `chat.qwen.ai/api/v2/chat/completions` 不同，不受 aliyun WAF 拦截。
//!
//! 注意：上游把参数越界统一回成 `403 membership required: upgrade your plan`
//! （实测：temperature ≥ 2、top_p > 1、presence/frequency_penalty > 2、n > 1、
//! response_format=json_object、图片宽或高 < 10 像素）。所以这里先把参数夹紧，
//! 图片尺寸也提前校验，避免把参数问题伪装成会员/权限问题。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

use super::{account, client, errors, models};

const CHAT_TIMEOUT_MS: u64 = 600_000;
const MAX_UPSTREAM_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_MESSAGES: usize = 2000;
const MAX_TOOLS: usize = 2000;

/// 规范化 messages：保留 OpenAI 原生字段（tool_calls / tool_call_id / name / content 数组）。
fn build_messages(messages: &Value) -> Result<Vec<Value>> {
    let rows = messages
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| Error::http(400, "千问国际版请求缺少 messages"))?;
    if rows.len() > MAX_MESSAGES {
        return Err(Error::http(
            413,
            format!("千问国际版单次消息历史过长（{} 条，最多 {MAX_MESSAGES} 条）", rows.len()),
        ));
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if !row.is_object() {
            return Err(Error::http(400, "千问国际版 messages 项必须是对象"));
        }
        let raw_role = row["role"].as_str().unwrap_or("");
        let role = match raw_role {
            "system" | "user" | "assistant" | "tool" => raw_role,
            "developer" => "system",
            "function" => "tool",
            _ => return Err(Error::http(400, format!("千问国际版不支持的消息角色：{raw_role}"))),
        };
        let has_tool_calls = row["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty());
        let mut item = json!({ "role": role });
        if row["content"].is_null() && has_tool_calls {
            item["content"] = Value::Null;
        } else {
            item["content"] = content_value(&row["content"])?;
        }
        if let Some(tool_call_id) = row.get("tool_call_id").filter(|v| v.is_string()) {
            item["tool_call_id"] = tool_call_id.clone();
        }
        if let Some(name) = row.get("name").filter(|v| v.is_string()) {
            item["name"] = name.clone();
        }
        if has_tool_calls {
            item["tool_calls"] = row["tool_calls"].clone();
        }
        out.push(item);
    }
    Ok(out)
}

/// content 允许字符串、null 或 OpenAI 多模态块数组（text / image_url）。
fn content_value(content: &Value) -> Result<Value> {
    match content {
        Value::Null => Ok(json!("")),
        Value::String(s) => Ok(json!(s)),
        Value::Array(parts) => {
            let mut out: Vec<Value> = Vec::with_capacity(parts.len());
            let mut has_image = false;
            for part in parts {
                let kind = part["type"].as_str().unwrap_or("");
                match kind {
                    "text" | "input_text" => {
                        out.push(json!({ "type": "text", "text": part["text"].as_str().unwrap_or("") }));
                    }
                    "image_url" => {
                        let url = part["image_url"]["url"]
                            .as_str()
                            .or_else(|| part["image_url"].as_str())
                            .unwrap_or("");
                        if url.trim().is_empty() {
                            return Err(Error::http(400, "千问国际版图片块缺少 image_url.url")
                                .with_code("qwenintl_image_invalid"));
                        }
                        super::image::check(url)?;
                        out.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                        has_image = true;
                    }
                    "input_image" => {
                        let url = part["image_url"]["url"]
                            .as_str()
                            .or_else(|| part["image_url"].as_str())
                            .unwrap_or("");
                        if url.trim().is_empty() {
                            return Err(Error::http(400, "千问国际版图片块缺少 image_url")
                                .with_code("qwenintl_image_invalid"));
                        }
                        super::image::check(url)?;
                        out.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                        has_image = true;
                    }
                    _ => {}
                }
            }
            if has_image {
                Ok(json!(out))
            } else {
                let mut text = String::new();
                for item in &out {
                    text.push_str(item["text"].as_str().unwrap_or(""));
                }
                Ok(json!(text))
            }
        }
        _ => Err(Error::http(400, "千问国际版消息 content 必须是字符串或文本块数组")),
    }
}

fn build_upstream_body(
    requested_model: &str,
    mut messages: Vec<Value>,
    body: &Value,
    bridge: Option<&super::bridge::Bridge>,
) -> Result<Value> {
    let model = models::resolve_model(requested_model);
    let mut out = json!({
        "model": model,
        "messages": messages.clone(),
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if let Some(bridge) = bridge {
        // 工具数超过上游原生上限：改用文本协议，工具声明写进 system 指令。
        let instruction = bridge.instruction();
        let mut injected = false;
        if let Some(first) = messages.first_mut() {
            if first["role"] == "system" {
                let merged = match first["content"].as_str() {
                    Some(existing) => format!("{instruction}\n{existing}"),
                    None => instruction.clone(),
                };
                first["content"] = json!(merged);
                injected = true;
            }
        }
        if !injected {
            messages.insert(0, json!({ "role": "system", "content": instruction }));
        }
        out["messages"] = json!(messages);
    } else if let Some(tools) = body.get("tools").filter(|v| !v.is_null()) {
        let rows = tools.as_array().ok_or_else(|| Error::http(400, "千问国际版 tools 必须是数组"))?;
        // tool_choice=none 表示本轮禁用工具：不下发 tools，避免超量时被上游拒绝。
        let disabled = body["tool_choice"].as_str() == Some("none");
        if !disabled {
            if rows.len() > MAX_TOOLS {
                return Err(Error::http(400, format!("千问国际版 tools 最多 {MAX_TOOLS} 个")));
            }
            if !rows.is_empty() {
                out["tools"] = tools.clone();
            }
        }
    }
    if bridge.is_none() {
        if let Some(choice) = body.get("tool_choice").filter(|v| !v.is_null()) {
            out["tool_choice"] = choice.clone();
        }
        if let Some(parallel) = body.get("parallel_tool_calls").filter(|v| v.is_boolean()) {
            out["parallel_tool_calls"] = parallel.clone();
        }
    }
    for key in [
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "stop",
        "reasoning_effort",
        "enable_thinking",
        "n",
        "presence_penalty",
        "frequency_penalty",
        "response_format",
    ] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            out[key] = value.clone();
        }
    }
    clamp_params(&mut out);
    Ok(out)
}

/// 把客户端传来的越界参数夹回上游接受的范围。
fn clamp_params(out: &mut Value) {
    fn number(value: &Value) -> Option<f64> {
        value.as_f64().filter(|n| n.is_finite())
    }
    if let Some(temperature) = out.get("temperature").and_then(number) {
        let clamped = temperature.clamp(0.0, 1.0);
        if (clamped - temperature).abs() > f64::EPSILON {
            out["temperature"] = json!(clamped);
        }
    }
    if let Some(top_p) = out.get("top_p").and_then(number) {
        let clamped = top_p.clamp(0.0, 0.95);
        if (clamped - top_p).abs() > f64::EPSILON {
            out["top_p"] = json!(clamped);
        }
    }
    for key in ["presence_penalty", "frequency_penalty"] {
        if let Some(penalty) = out.get(key).and_then(number) {
            let clamped = penalty.clamp(-2.0, 2.0);
            if (clamped - penalty).abs() > f64::EPSILON {
                out[key] = json!(clamped);
            }
        }
    }
    // 上游只支持单候选；n>1 会得到误导性的 403。
    if out.get("n").is_some_and(|n| n.as_i64().is_some_and(|n| n > 1)) {
        out["n"] = json!(1);
    }
    // response_format=json_object 不被接受，改写成等价的 json_schema。
    if out.pointer("/response_format/type").and_then(Value::as_str) == Some("json_object") {
        out["response_format"] = json!({
            "type": "json_schema",
            "json_schema": { "name": "response", "schema": { "type": "object", "additionalProperties": true } }
        });
    }
}

struct StreamOut {
    id: String,
    created: i64,
    model: String,
    started: bool,
    role_sent: bool,
    meaningful: bool,
    usage: Option<Value>,
    /// 工具数超过上游上限时启用：把正文累积起来，结束时还原成原生 tool_calls。
    bridge: Option<super::bridge::Bridge>,
    pending: String,
    pending_reasoning: String,
}

impl StreamOut {
    fn new(model: &str) -> Self {
        Self {
            id: format!("chatcmpl-qwintl-{}", super::util::random_hex(12).unwrap_or_else(|_| sdk::now().to_string())),
            created: sdk::now() / 1000,
            model: model.to_string(),
            started: false,
            role_sent: false,
            meaningful: false,
            usage: None,
            bridge: None,
            pending: String::new(),
            pending_reasoning: String::new(),
        }
    }

    fn with_bridge(mut self, bridge: Option<super::bridge::Bridge>) -> Self {
        self.bridge = bridge;
        self
    }

    /// 桥接模式下的收尾：把累积的正文还原成 tool_calls 或纯文本。
    fn finish(&mut self, reason: &str) -> Result<()> {
        if let Some(bridge) = self.bridge.as_ref() {
            // 模型偶尔把约定的 JSON 写进思考内容、正文留空，这里一并兜底。
            let mut message = bridge.parse_calls(&self.pending)?;
            if message.is_none() && bridge.has_marker(&self.pending_reasoning) {
                message = bridge.parse_calls(&self.pending_reasoning)?;
            }
            self.pending.clear();
            self.pending_reasoning.clear();
            match message {
                Some(message) => {
                    if let Some(calls) = message["tool_calls"].as_array() {
                        self.emit(json!({ "tool_calls": calls }), Some("tool_calls"))?;
                        return Ok(());
                    }
                    let content = message["content"].as_str().unwrap_or("").to_string();
                    self.emit(json!({ "content": content }), Some("stop"))?;
                    return Ok(());
                }
                None => {
                    if bridge.has_marker(&self.pending) {
                        return Err(Error::http(502, "上游返回了不完整的工具调用"));
                    }
                    if bridge.forced() {
                        return Err(Error::http(502, "上游没有按要求调用工具"));
                    }
                    let content = std::mem::take(&mut self.pending);
                    self.emit(json!({ "content": content }), Some("stop"))?;
                    return Ok(());
                }
            }
        }
        self.emit(json!({}), Some(reason))
    }

    fn emit(&mut self, mut delta: Value, finish: Option<&str>) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        if !self.role_sent {
            if let Some(object) = delta.as_object_mut() {
                if !object.contains_key("role") {
                    object.insert("role".into(), json!("assistant"));
                }
                self.role_sent = true;
            } else {
                delta = json!({ "role": "assistant" });
                self.role_sent = true;
            }
        }
        let mut chunk = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        });
        if finish.is_some() {
            if let Some(usage) = self.usage.take() {
                chunk["usage"] = usage;
            }
        }
        sdk::stream_event(&chunk)
    }

    fn emit_usage_only(&mut self) -> Result<()> {
        if let Some(usage) = self.usage.take() {
            if !self.started {
                sdk::stream_head(200)?;
                self.started = true;
            }
            let chunk = json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": usage
            });
            sdk::stream_event(&chunk)?;
        }
        Ok(())
    }
}

fn chunk_error(value: &Value) -> Option<Error> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Some(errors::http_error(502, value));
    }
    if value.get("success") == Some(&Value::Bool(false)) {
        return Some(errors::http_error(502, value));
    }
    None
}

/// 归一化上游 delta：补齐 tool_calls 的 index，去掉空串字段。
fn extract_delta(choice: &Value) -> Option<Value> {
    let delta = if choice["delta"].is_object() {
        &choice["delta"]
    } else if choice["message"].is_object() {
        &choice["message"]
    } else {
        return None;
    };
    let mut out = serde_json::Map::new();
    if let Some(role) = delta.get("role").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        out.insert("role".into(), json!(role));
    }
    if let Some(content) = delta.get("content").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        out.insert("content".into(), json!(content));
    }
    if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        out.insert("reasoning_content".into(), json!(reasoning));
    }
    if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()).filter(|rows| !rows.is_empty()) {
        let mut normalized = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            let mut item = call.clone();
            if item.is_object() && item.get("index").is_none() {
                item["index"] = json!(index);
            }
            normalized.push(item);
        }
        out.insert("tool_calls".into(), Value::Array(normalized));
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn handle_event(data: &str, out: &mut StreamOut, finished: &mut bool, done: &mut bool) -> Result<()> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed == "[DONE]" {
        *done = true;
        return Ok(());
    }
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|_| Error::http(502, "千问国际版流式事件不是有效 JSON"))?;
        if let Some(error) = chunk_error(&value) {
            return Err(error);
        }
        if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
            out.usage = Some(usage.clone());
        }
        let Some(choices) = value.get("choices").and_then(|v| v.as_array()) else { continue };
        if choices.is_empty() {
            if *finished {
                out.emit_usage_only()?;
            }
            continue;
        }
        for choice in choices {
            if let Some(delta) = extract_delta(choice) {
                let meaningful = delta.get("content").is_some()
                    || delta.get("reasoning_content").is_some()
                    || delta.get("tool_calls").is_some();
                if meaningful {
                    out.meaningful = true;
                }
                if out.bridge.is_some() {
                    // 桥接模式：正文累积待还原，思考内容照常流式回传。
                    if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                        out.pending.push_str(content);
                    }
                    if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                        out.pending_reasoning.push_str(reasoning);
                    }
                    let mut passthrough = delta.clone();
                    if let Some(object) = passthrough.as_object_mut() {
                        object.remove("content");
                        object.remove("tool_calls");
                    }
                    if passthrough.as_object().is_some_and(|o| !o.is_empty()) {
                        out.emit(passthrough, None)?;
                    }
                } else {
                    out.emit(delta, None)?;
                }
            }
            let finish = choice
                .get("finish_reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && *s != "null");
            if let Some(reason) = finish {
                if !*finished {
                    out.finish(reason)?;
                    *finished = true;
                }
            }
        }
    }
    Ok(())
}

fn emit_json_completion(value: &Value, out: &mut StreamOut) -> Result<()> {
    if let Some(error) = chunk_error(value) {
        return Err(error);
    }
    if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
        out.usage = Some(usage.clone());
    }
    let choices = value
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::http(502, "千问国际版响应缺少 choices"))?;
    for choice in choices {
        let delta = if choice["message"].is_object() {
            choice["message"].clone()
        } else if choice["delta"].is_object() {
            choice["delta"].clone()
        } else {
            continue;
        };
        let meaningful = delta.get("content").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
            || delta.get("reasoning_content").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
            || delta["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty());
        if meaningful {
            out.meaningful = true;
        }
        if out.bridge.is_some() {
            if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                out.pending.push_str(content);
            }
            if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                out.pending_reasoning.push_str(reasoning);
            }
            let mut passthrough = delta.clone();
            if let Some(object) = passthrough.as_object_mut() {
                object.remove("content");
                object.remove("tool_calls");
            }
            if passthrough.as_object().is_some_and(|o| !o.is_empty()) {
                out.emit(passthrough, None)?;
            }
        } else {
            out.emit(delta, None)?;
        }
        let finish = choice
            .get("finish_reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && *s != "null")
            .unwrap_or("stop");
        out.finish(finish)?;
    }
    out.emit_usage_only()?;
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(())
}

fn consume_response(mut response: http::Response, out: &mut StreamOut) -> Result<()> {
    let content_type = response.headers["content-type"].as_str().unwrap_or("").to_ascii_lowercase();
    if content_type.contains("application/json") {
        let bytes = response.bytes(8 * 1024 * 1024)?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| Error::http(502, "千问国际版返回的不是合法 JSON"))?;
        return emit_json_completion(&value, out);
    }
    if content_type.contains("text/html") {
        return Err(Error::http(502, "千问国际版返回了网页而不是模型回答"));
    }
    let mut decoder = SseDecoder::default();
    let mut finished = false;
    let mut done = false;
    while let Some(bytes) = response.read()? {
        for data in decoder.push(&bytes)? {
            handle_event(&data, out, &mut finished, &mut done)?;
            if done {
                break;
            }
        }
        if done {
            break;
        }
    }
    if !done {
        for data in decoder.push(b"\n\n")? {
            handle_event(&data, out, &mut finished, &mut done)?;
            if done {
                break;
            }
        }
    }
    if !out.meaningful {
        return Err(Error::http(502, "千问国际版未返回任何回答内容"));
    }
    if !finished {
        out.finish("stop")?;
    }
    out.emit_usage_only()?;
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(())
}

fn finalize_error(mut error: Error, token: &str) -> Error {
    if account::is_auth_error(&error) {
        error.status = Some(401);
        error.code = Some("qwenintl_token_expired".to_string());
        if !error.message.contains("请重新授权") {
            error.message = format!("{}（千问国际版登录已失效，请重新授权）", error.message);
        }
    }
    if !token.is_empty() {
        error.message = error.message.replace(token, "[凭据已隐藏]");
    }
    error
}

pub fn forward(mut params: Value) -> Result<()> {
    let wire_model = params["wire_model"].as_str().map(str::to_string);
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    if !body.is_object() {
        return Err(Error::http(400, "千问国际版请求体必须是 JSON 对象"));
    }
    let requested_model = wire_model
        .or_else(|| body["model"].as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::http(400, "千问国际版请求缺少模型 model"))?;
    let messages = build_messages(&body["messages"])?;
    let bridge = super::bridge::Bridge::build(&body)?;
    let upstream_body = build_upstream_body(&requested_model, messages, &body, bridge.as_ref())?;
    let serialized_len = upstream_body.to_string().len();
    if serialized_len > MAX_UPSTREAM_BODY_BYTES {
        return Err(Error::http(
            413,
            format!("千问国际版请求体过大（{serialized_len} 字节，上限 {MAX_UPSTREAM_BODY_BYTES} 字节），请缩短上下文"),
        )
        .with_code("qwenintl_prompt_budget_exceeded"));
    }

    let token = account::ensure()?;
    let url = format!("{}/chat/completions", client::COMPAT_ORIGIN);
    let mut headers = client::json_headers(&token);
    headers["Accept"] = json!("text/event-stream");
    let response = match http::open_timeout("POST", &url, headers, Some(&upstream_body), CHAT_TIMEOUT_MS) {
        Ok(response) => response,
        Err(error) => return Err(finalize_error(error, &token)),
    };
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let bytes = response.bytes(4 * 1024 * 1024)?;
        let error = errors::from_bytes(status, &bytes);
        return Err(finalize_error(error, &token));
    }
    let mut out = StreamOut::new(&requested_model).with_bridge(bridge);
    match consume_response(response, &mut out) {
        Ok(()) => Ok(()),
        Err(error) => {
            let error = finalize_error(error, &token);
            if out.started {
                sdk::stream_event(&errors::event(&error))?;
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_messages_preserves_native_tool_roles() {
        let messages = json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": [{"type": "text", "text": "查天气"}]},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "w", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "晴"}
        ]);
        let out = build_messages(&messages).unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out[1]["content"], "查天气");
        assert_eq!(out[2]["content"], Value::Null);
        assert_eq!(out[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(out[3]["role"], "tool");
        assert_eq!(out[3]["tool_call_id"], "c1");
    }

    #[test]
    fn forwards_image_content_parts() {
        let msgs = json!([{"role": "user", "content": [
            {"type": "text", "text": "看图"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            {"type": "text", "text": "这啥"}
        ]}]);
        let out = build_messages(&msgs).unwrap();
        let content = out[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(content[2]["text"], "这啥");
    }

    #[test]
    fn accepts_image_url_string_and_rejects_missing_url() {
        let ok = json!([{"role": "user", "content": [{"type": "image_url", "image_url": "data:image/jpeg;base64,BBBB"}]}]);
        let out = build_messages(&ok).unwrap();
        assert_eq!(out[0]["content"][0]["image_url"]["url"], "data:image/jpeg;base64,BBBB");
        let bad = json!([{"role": "user", "content": [{"type": "image_url", "image_url": {}}]}]);
        let err = build_messages(&bad).unwrap_err();
        assert_eq!(err.status, Some(400));
        assert_eq!(err.code.as_deref(), Some("qwenintl_image_invalid"));
    }

    #[test]
    fn clamps_parameters_the_upstream_rejects() {
        let body = json!({
            "model": "qwen3.8-max",
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 2.5,
            "top_p": 1.5,
            "presence_penalty": 3,
            "frequency_penalty": -4,
            "n": 4,
            "response_format": {"type": "json_object"}
        });
        let out = build_upstream_body("qwen3.8-max", build_messages(&body["messages"]).unwrap(), &body, None)
        .unwrap();
        assert_eq!(out["temperature"], 1.0);
        assert_eq!(out["top_p"], 0.95);
        assert_eq!(out["presence_penalty"], 2.0);
        assert_eq!(out["frequency_penalty"], -2.0);
        assert_eq!(out["n"], 1);
        assert_eq!(out["response_format"]["type"], "json_schema");
    }

    #[test]
    fn keeps_in_range_parameters_untouched() {
        let body = json!({
            "model": "qwen3.8-max",
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 0.7,
            "top_p": 0.9,
            "n": 1,
            "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema": {"type": "object"}}}
        });
        let out = build_upstream_body("qwen3.8-max", build_messages(&body["messages"]).unwrap(), &body, None)
        .unwrap();
        assert_eq!(out["temperature"], 0.7);
        assert_eq!(out["top_p"], 0.9);
        assert_eq!(out["response_format"]["type"], "json_schema");
    }

    #[test]
    fn upstream_body_keeps_tools_and_reasoning() {
        let body = json!({
            "model": "qwen-intl-qwen4-max",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "w", "parameters": {"type": "object"}}}],
            "reasoning_effort": "high",
            "enable_thinking": true
        });
        let out = build_upstream_body("qwen-intl-qwen4-max", build_messages(&body["messages"]).unwrap(), &body, None).unwrap();
        assert_eq!(out["model"], "qwen4-max");
        assert_eq!(out["stream"], true);
        assert_eq!(out["reasoning_effort"], "high");
        assert_eq!(out["enable_thinking"], true);
        assert!(out["tools"].is_array());
    }

    #[test]
    fn extracts_reasoning_and_tool_calls() {
        let choice = json!({
            "delta": {
                "role": "assistant",
                "content": "你好",
                "reasoning_content": "想一想",
                "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "CurrentTime", "arguments": "{}"}}]
            },
            "finish_reason": "null"
        });
        let delta = extract_delta(&choice).unwrap();
        assert_eq!(delta["reasoning_content"], "想一想");
        assert_eq!(delta["content"], "你好");
        assert_eq!(delta["tool_calls"][0]["index"], 0);
        assert_eq!(delta["tool_calls"][0]["function"]["name"], "CurrentTime");
    }
}
