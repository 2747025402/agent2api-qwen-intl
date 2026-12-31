//! 工具桥：上游 `api.qwen.ai/compatible-mode/v1` 只接受 **≤128** 个 `tools`，
//! 超出就回一条与参数无关的
//! `400 tools must be a valid array of tool definitions`。
//!
//! DSH 这类客户端一次会带 200~300 个工具（内置 + 两个 MCP 服务器），原生透传必然失败。
//! 这里在插件侧把超量工具改写成文本协议：工具声明写进 system 指令，模型按约定输出
//! 一个 JSON 对象，插件再把它还原成原生 `tool_calls`，客户端完全无感。

use agent2api_wasm_sdk::{json, Error, Result, Value};

/// 上游原生 `tools` 数组的硬上限（实测：128 通过，129 报上面那条 400）。
pub const NATIVE_TOOL_LIMIT: usize = 128;

pub struct Bridge {
    marker: String,
    names: Vec<String>,
    forced: bool,
    parallel: bool,
    declarations: Value,
}

impl Bridge {
    /// 仅当工具数超过上游原生上限时构建桥接；否则返回 `None`（继续走原生 `tools`）。
    pub fn build(body: &Value) -> Result<Option<Self>> {
        Self::build_inner(body, None)
    }

    /// `marker` 只在单元测试里显式给（宿主随机数在非 Wasm 环境下不可用）。
    fn build_inner(body: &Value, marker: Option<&str>) -> Result<Option<Self>> {
        let rows = match body.get("tools") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(rows)) => rows,
            _ => return Err(Error::http(400, "千问国际版 tools 必须是数组")),
        };
        if rows.len() <= NATIVE_TOOL_LIMIT {
            return Ok(None);
        }
        let mut names: Vec<String> = Vec::with_capacity(rows.len());
        for row in rows {
            if !row.is_object() || row["type"] != "function" {
                return Err(Error::http(400, "千问国际版 tools 只支持 function 类型"));
            }
            let name = row["function"]["name"].as_str().unwrap_or("");
            if name.is_empty() || name.len() > 128 || names.iter().any(|n| n == name) {
                return Err(Error::http(400, "千问国际版工具名无效或重复"));
            }
            names.push(name.to_string());
        }
        let forced = match body.get("tool_choice") {
            None | Some(Value::Null) => false,
            Some(Value::String(choice)) if choice == "auto" => false,
            Some(Value::String(choice)) if choice == "required" => true,
            Some(Value::String(choice)) if choice == "none" => return Ok(None),
            Some(choice) if choice.is_object() => {
                let name = choice["function"]["name"].as_str().unwrap_or("");
                if !names.iter().any(|n| n == name) {
                    return Err(Error::http(400, "tool_choice 必须选择已声明的工具"));
                }
                names.retain(|n| n == name);
                true
            }
            _ => false,
        };
        let marker = match marker {
            Some(marker) => marker.to_string(),
            None => format!("agent2api_tools_{}", super::util::random_hex(16)?),
        };
        Ok(Some(Self {
            marker,
            names,
            forced,
            parallel: body["parallel_tool_calls"] != false,
            declarations: json!(rows),
        }))
    }

    pub fn instruction(&self) -> String {
        format!(
            "The client has declared the tools listed below. They run on the client, not on the server; \
do not claim to have executed them yourself. To call tools, reply with ONLY one JSON object of the \
form {{\"{}\":[{{\"name\":\"<declared name>\",\"arguments\":{{...}}}}]}} and nothing else. \
Tool results will arrive in the next request. If no tool is needed, reply with plain text. \
Tool use is {}. Parallel use is {}. Allowed names: {}. Definitions: {}.\n",
            self.marker,
            if self.forced { "required" } else { "optional" },
            if self.parallel { "allowed" } else { "forbidden" },
            json!(self.names),
            self.declarations
        )
    }

    /// 尝试从模型正文里解析出工具调用。返回 `Ok(Some(message))` 表示解析成功，
    /// `Ok(None)` 表示这段文本里没有调用（按普通回答处理）。
    ///
    /// 模型不一定遵守约定的 JSON：Qwen 训练时见过自己的函数调用格式
    /// `<tool_call><function=NAME><parameter=KEY>value</parameter></function></tool_call>`，
    /// 实际会时不时输出这种文本，所以这里两种格式都认。
    pub fn parse_calls(&self, text: &str) -> Result<Option<Value>> {
        if let Some(message) = self.parse_marker_calls(text)? {
            return Ok(Some(message));
        }
        if let Some(message) = self.parse_tag_calls(text)? {
            return Ok(Some(message));
        }
        Ok(None)
    }

    fn parse_marker_calls(&self, text: &str) -> Result<Option<Value>> {
        let trimmed = strip_fences(text.trim());
        let parsed: Option<Value> = serde_json::from_str(trimmed).ok().or_else(|| {
            let start = trimmed.find('{')?;
            let end = trimmed.rfind('}')?;
            if end <= start {
                return None;
            }
            serde_json::from_str(&trimmed[start..=end]).ok()
        });
        let Some(calls) = parsed.as_ref().and_then(|value| value.get(&self.marker)) else {
            return Ok(None);
        };
        let calls = calls
            .as_array()
            .filter(|calls| !calls.is_empty())
            .ok_or_else(|| Error::http(502, "上游工具调用格式无效"))?;
        let mut normalized = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            let name = call["name"].as_str().unwrap_or("");
            let arguments = if call["arguments"].is_object() {
                call["arguments"].to_string()
            } else if let Some(raw) = call["arguments"].as_str() {
                raw.to_string()
            } else {
                return Err(Error::http(502, "上游工具调用缺少参数"));
            };
            normalized.push(self.call(index, name, arguments)?);
        }
        self.finish_calls(normalized)
    }

    /// 解析 Qwen 原生的文本工具调用格式：
    /// `<tool_call>\n<function=NAME>\n<parameter=KEY>\n值\n</parameter>\n</function>\n</tool_call>`
    fn parse_tag_calls(&self, text: &str) -> Result<Option<Value>> {
        let mut normalized = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("<tool_call>") {
            let after = &rest[start + "<tool_call>".len()..];
            let (block, tail) = match after.find("</tool_call>") {
                Some(end) => (&after[..end], &after[end + "</tool_call>".len()..]),
                // 没有闭合标签说明流被截断（例如 max_tokens 用尽），此时参数不完整，
                // 宁可按失败处理让客户端重试，也不要把半个调用交给客户端执行。
                None => {
                    return Err(Error::http(502, "上游返回了不完整的工具调用"));
                }
            };
            if let Some((name, arguments)) = self.parse_tag_block(block) {
                normalized.push(self.call(normalized.len(), &name, arguments)?);
            }
            rest = tail;
            if rest.is_empty() {
                break;
            }
        }
        self.finish_calls(normalized)
    }

    fn parse_tag_block(&self, block: &str) -> Option<(String, String)> {
        let open = block.find("<function=")?;
        let rest = &block[open + "<function=".len()..];
        let close = rest.find('>')?;
        let name = rest[..close].trim().trim_matches('"').to_string();
        let mut parameters = serde_json::Map::new();
        let mut body = &rest[close + 1..];
        while let Some(start) = body.find("<parameter=") {
            let after = &body[start + "<parameter=".len()..];
            let key_end = after.find('>')?;
            let key = after[..key_end].trim().trim_matches('"').to_string();
            let value_rest = &after[key_end + 1..];
            let (raw, tail) = match value_rest.find("</parameter>") {
                Some(end) => (&value_rest[..end], &value_rest[end + "</parameter>".len()..]),
                None => (value_rest, ""),
            };
            let value = match serde_json::from_str::<Value>(raw.trim()) {
                Ok(parsed) => parsed,
                Err(_) => json!(raw.trim()),
            };
            parameters.insert(key, value);
            body = tail;
            if body.is_empty() {
                break;
            }
        }
        Some((name, Value::Object(parameters).to_string()))
    }

    fn call(&self, index: usize, name: &str, arguments: String) -> Result<Value> {
        if !self.names.iter().any(|n| n == name) || arguments.len() > 256 * 1024 {
            return Err(Error::http(502, "上游返回了未声明的工具或无效参数"));
        }
        Ok(json!({
            "index": index,
            "id": format!("call_{}_{index}", self.marker),
            "type": "function",
            "function": { "name": name, "arguments": arguments }
        }))
    }

    fn finish_calls(&self, calls: Vec<Value>) -> Result<Option<Value>> {
        if calls.is_empty() {
            return Ok(None);
        }
        if !self.parallel && calls.len() > 1 {
            return Err(Error::http(502, "上游未遵守禁止并行工具的选项"));
        }
        Ok(Some(json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": calls
        })))
    }

    pub fn has_marker(&self, text: &str) -> bool {
        text.contains(&self.marker)
    }

    pub fn forced(&self) -> bool {
        self.forced
    }
}

fn strip_fences(text: &str) -> &str {
    if !text.starts_with("```") {
        return text;
    }
    let body = match text.find('\n') {
        Some(index) => &text[index + 1..],
        None => return text,
    };
    match body.rfind("```") {
        Some(index) => &body[..index],
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(count: usize) -> Value {
        json!((0..count)
            .map(|index| json!({
                "type": "function",
                "function": {
                    "name": format!("tool_{index}"),
                    "description": "d",
                    "parameters": { "type": "object", "properties": {} }
                }
            }))
            .collect::<Vec<_>>())
    }

    #[test]
    fn stays_native_at_or_below_limit() {
        let body = json!({ "tools": rows(128) });
        assert!(Bridge::build_inner(&body, Some("m")).unwrap().is_none());
    }

    #[test]
    fn bridges_above_limit_and_parses_calls() {
        let body = json!({ "tools": rows(200), "tool_choice": "auto" });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        assert!(bridge.instruction().contains("tool_199"));
        let text = format!("{{\"{}\":[{{\"name\":\"tool_7\",\"arguments\":{{\"a\":\"hi\"}}}}]}}", bridge.marker);
        let message = bridge.parse_calls(&text).unwrap().unwrap();
        assert_eq!(message["tool_calls"][0]["function"]["name"], "tool_7");
        assert_eq!(message["tool_calls"][0]["function"]["arguments"], "{\"a\":\"hi\"}");
    }

    #[test]
    fn plain_text_and_forced_choice() {
        let body = json!({ "tools": rows(200) });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        assert!(bridge.parse_calls("普通回答").unwrap().is_none());
        assert!(!bridge.forced());
        let forced = json!({ "tools": rows(200), "tool_choice": "required" });
        assert!(Bridge::build_inner(&forced, Some("agent2api_tools_test")).unwrap().unwrap().forced());
    }

    #[test]
    fn rejects_undeclared_tool() {
        let body = json!({ "tools": rows(200) });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        let text = format!("{{\"{}\":[{{\"name\":\"nope\",\"arguments\":{{}}}}]}}", bridge.marker);
        assert!(bridge.parse_calls(&text).is_err());
    }

    #[test]
    fn parses_qwen_tag_tool_calls() {
        let body = json!({ "tools": rows(200) });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        let text = "<tool_call>\n<function=tool_7>\n<parameter=a>\nhi\n</parameter>\n</function>\n</tool_call>";
        let message = bridge.parse_calls(text).unwrap().unwrap();
        assert_eq!(message["tool_calls"][0]["function"]["name"], "tool_7");
        assert_eq!(message["tool_calls"][0]["function"]["arguments"], "{\"a\":\"hi\"}");
    }

    #[test]
    fn parses_nested_tag_arguments_as_json() {
        let body = json!({ "tools": rows(200) });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        let text = "<tool_call>\n<function=tool_1>\n<parameter=todos>\n[{\"content\":\"x\",\"status\":\"pending\"}]\n</parameter>\n</function>\n</tool_call>";
        let message = bridge.parse_calls(text).unwrap().unwrap();
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"],
            "{\"todos\":[{\"content\":\"x\",\"status\":\"pending\"}]}"
        );
    }

    #[test]
    fn truncated_tag_call_is_an_error_not_text() {
        let body = json!({ "tools": rows(200) });
        let bridge = Bridge::build_inner(&body, Some("agent2api_tools_test")).unwrap().unwrap();
        let text = "<tool_call>\n<function=tool_1>\n<parameter=todos>\n[{\"content\":\"x\"";
        assert!(bridge.parse_calls(text).is_err());
    }
}
