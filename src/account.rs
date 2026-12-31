//! 账号凭据：千问国际版 OAuth 设备令牌（access_token + refresh_token）。
//!
//! 账号身份 = JWT 的 `sub`（即 Qwen 用户 id），跨重登/跨登录方式稳定。
//! 续期：`POST https://auth.qwen.ai/api/oauth/token`（grant_type=refresh_token）。
//! 续期成功后用 `account.update` CAS 回写，保持同一账号记录。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};

use super::{client, errors, util};

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

pub fn access_of(secret: &Value) -> String {
    text(secret, &["accessToken", "access_token", "token", "access"])
}

pub fn refresh_of(secret: &Value) -> String {
    text(secret, &["refreshToken", "refresh_token", "refresh"])
}

pub fn client_id_of(secret: &Value) -> String {
    let explicit = text(secret, &["clientId", "client_id"]);
    if explicit.is_empty() {
        // 默认用桌面端 client：qwen-code-cli 的设备令牌在 api.qwen.ai 会员通道会被
        // 一律回成 `403 membership required`，桌面端 client 才能正常调用。
        client::CLIENT_DESKTOP.to_string()
    } else {
        explicit
    }
}

/// 解析用户粘贴的输入：可以是裸 access_token、JSON 字符串，或桌面端凭据文件全文。
pub fn parse_input(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::http(400, "请粘贴千问国际版 access_token 或凭据 JSON"));
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|_| Error::http(400, "凭据 JSON 解析失败"))?;
        let nested = value
            .get("tokens")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(value.clone());
        let access = text(&nested, &["access_token", "accessToken", "token"]);
        if access.is_empty() {
            return Err(Error::http(400, "凭据 JSON 中缺少 access_token"));
        }
        return Ok(json!({
            "accessToken": access,
            "refreshToken": text(&nested, &["refresh_token", "refreshToken"]),
            "clientId": text(&value, &["clientId", "client_id"]),
            "expiresAt": nested["expires_at"].as_i64()
                .or_else(|| nested["expiresAt"].as_i64())
                .or_else(|| nested["expires_in"].as_i64().map(|s| sdk::now() + s * 1000)),
            "userId": text(&nested, &["sub", "user_id", "userId", "uid"]),
            "name": text(&nested, &["name"]),
            "email": text(&nested, &["email"]),
            "source": "manual"
        }));
    }
    // 裸 token
    Ok(json!({
        "accessToken": trimmed,
        "refreshToken": "",
        "clientId": "",
        "expiresAt": util::jwt_expiry_ms(trimmed).unwrap_or(0),
        "userId": util::jwt_subject(trimmed).unwrap_or_default(),
        "name": "",
        "email": "",
        "source": "manual"
    }))
}

/// 用 userinfo 在线校验并补全昵称 / 邮箱。
///
/// 粘贴进来的桌面端凭据文件经常是“access_token 已过期但 refresh_token 还有效”，
/// 这时先自动续期一次再校验，避免用户看到的是一句「令牌无效或已过期」。
pub fn validate(secret: &Value) -> Result<Value> {
    let access = access_of(secret);
    if access.is_empty() {
        return Err(Error::http(401, "千问国际版账号缺少 access_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    let mut working = secret.clone();
    let info = match client::userinfo(&access) {
        Ok(info) => info,
        Err(error) if matches!(error.status, Some(401) | Some(403)) && !refresh_of(secret).is_empty() => {
            working = renew_once(secret)?;
            client::userinfo(&access_of(&working)).map_err(|mut error| {
                error.status = Some(401);
                error.code = Some("qwenintl_token_expired".to_string());
                error.message = "千问国际版令牌已过期且续期失败，请重新授权".to_string();
                error
            })?
        }
        Err(mut error) => {
            if error.status == Some(401) || error.status == Some(403) {
                error.status = Some(401);
                error.code = Some("qwenintl_token_expired".to_string());
                error.message = "千问国际版令牌无效或已过期，请重新授权".to_string();
            }
            return Err(error);
        }
    };
    let mut out = working;
    if let Some(sub) = info["sub"].as_str().filter(|s| !s.is_empty()) {
        out["userId"] = json!(sub);
    }
    if let Some(name) = info["name"].as_str().filter(|s| !s.trim().is_empty()) {
        out["name"] = json!(name.trim());
    }
    if let Some(email) = info["email"].as_str().filter(|s| !s.trim().is_empty()) {
        out["email"] = json!(email.trim());
    }
    if let Some(member) = info["member_type"].as_str().filter(|s| !s.is_empty()) {
        out["memberType"] = json!(member);
    }
    Ok(out)
}

/// 用 secret 里的 refresh_token 续期一次，返回更新后的 secret（不落库）。
fn renew_once(secret: &Value) -> Result<Value> {
    let refresh = refresh_of(secret);
    if refresh.is_empty() {
        return Err(Error::http(401, "千问国际版账号缺少 refresh_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    let payload = client::refresh_token(&client_id_of(secret), &refresh)?;
    let access = payload["access_token"].as_str().unwrap_or("").to_string();
    if access.is_empty() {
        return Err(Error::http(401, "千问国际版续期未返回 access_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    let mut next = secret.clone();
    next["accessToken"] = json!(access.clone());
    if let Some(new_refresh) = payload["refresh_token"].as_str().filter(|s| !s.is_empty()) {
        next["refreshToken"] = json!(new_refresh);
    }
    next["expiresAt"] = json!(util::jwt_expiry_ms(&access)
        .unwrap_or_else(|| sdk::now() + payload["expires_in"].as_i64().unwrap_or(900) * 1000));
    Ok(next)
}

pub fn view(secret: &Value) -> Value {
    let access = access_of(secret);
    let tail: String = access
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let uid = text(secret, &["userId"]);
    let name = text(secret, &["name"]);
    let email = text(secret, &["email"]);
    let refresh = refresh_of(secret);
    let expires = secret["expiresAt"].as_i64().filter(|v| *v > 0);
    let mut out = json!({
        "name": if !name.is_empty() { name }
            else if !email.is_empty() { email.clone() }
            else { format!("千问国际版 {tail}") },
        "uid": uid,
        "userId": uid,
        "tokenTail": tail,
        "edition": "intl",
        "editionLabel": "国际版",
        "source": text(secret, &["source"]),
        "hasSession": !access.is_empty(),
        "hasAccessToken": !access.is_empty(),
        "hasRefreshToken": !refresh.is_empty(),
        "canRefresh": !refresh.is_empty(),
        "desktop": false
    });
    if !email.is_empty() {
        out["email"] = json!(email);
    }
    if let Some(at) = expires {
        out["expiresAt"] = json!(at);
    }
    out
}

pub fn identity(secret: &Value) -> Result<String> {
    let uid = text(secret, &["userId"]);
    if uid.is_empty() {
        return Err(Error::http(400, "千问国际版账号缺少稳定用户身份（userId）"));
    }
    Ok(format!("qwen-intl-{uid}"))
}

pub fn account_result(secret: Value) -> Result<Value> {
    Ok(json!({
        "identity": identity(&secret)?,
        "public": view(&secret),
        "secret": secret,
        "desktop": false
    }))
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let name_hint = text(params, &["name"]);
    let payload = &source["payload"];
    let inputs = if payload["inputs"].is_object() { &payload["inputs"] } else { payload };
    let raw = match source["kind"].as_str() {
        Some("manual") => text(inputs, &["accessToken", "access_token", "token", "credentialJson", "value"]),
        Some("file_text") => source["content"].as_str().unwrap_or("").to_string(),
        Some("desktop") => {
            return Err(Error::http(
                400,
                "千问国际版不读取本机桌面凭据，请使用设备授权或粘贴令牌",
            ))
        }
        _ => String::new(),
    };
    if raw.trim().is_empty() {
        return Err(Error::http(400, "请使用设备授权，或粘贴 access_token / 凭据 JSON"));
    }
    let mut parsed = parse_input(&raw)?;
    let refresh_input = text(inputs, &["refresh_token", "refreshToken"]);
    if parsed["refreshToken"].as_str().unwrap_or("").is_empty() && !refresh_input.is_empty() {
        parsed["refreshToken"] = json!(refresh_input);
    }
    let name = if name_hint.is_empty() { text(inputs, &["name"]) } else { name_hint };
    if !name.is_empty() {
        parsed["name"] = json!(name);
    }
    let validated = validate(&parsed)?;
    account_result(validated)
}

pub fn record() -> Result<Value> {
    let record = sdk::account()?;    if sdk::account_disabled(&record) {
        return Err(Error::coded("千问国际版账号已停用", "forbidden"));
    }
    Ok(record)
}

pub fn ensure() -> Result<String> {
    let record = record()?;
    let secret = record["secret"].clone();
    let access = access_of(&secret);
    if access.is_empty() {
        return Err(Error::http(401, "千问国际版账号缺少 access_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    let expires = secret["expiresAt"].as_i64().unwrap_or(0);
    if expires > sdk::now() + 60_000 || refresh_of(&secret).is_empty() {
        return Ok(access);
    }
    // 到期前续期；续期失败时若原 access 仍有效则继续使用。
    match refresh_with_record(&record) {
        Ok(token) => Ok(token),
        Err(error) => {
            if expires > sdk::now() {
                Ok(access)
            } else {
                Err(error)
            }
        }
    }
}

fn refresh_with_record(previous: &Value) -> Result<String> {
    let _lock = AccountLock::acquire()?;
    let current = record()?;
    if current["secret"] != previous["secret"] {
        return Err(Error::http(409, "千问国际版账号已变化，请重试").with_code("identity_changed"));
    }
    let secret = current["secret"].clone();
    let refresh = refresh_of(&secret);
    if refresh.is_empty() {
        return Err(Error::http(401, "千问国际版账号缺少 refresh_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    let client_id = client_id_of(&secret);
    let payload = client::refresh_token(&client_id, &refresh)?;
    let access = payload["access_token"].as_str().unwrap_or("").to_string();
    let new_refresh = payload["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| refresh.clone());
    let expires_in = payload["expires_in"].as_i64().unwrap_or(900);
    let mut next = secret.clone();
    next["accessToken"] = json!(access);
    next["refreshToken"] = json!(new_refresh);
    next["expiresAt"] = json!(util::jwt_expiry_ms(&access).unwrap_or(sdk::now() + expires_in * 1000));
    if let Some(sub) = util::jwt_subject(&access).filter(|s| !s.is_empty()) {
        if text(&next, &["userId"]).is_empty() {
            next["userId"] = json!(sub);
        }
    }
    let public = view(&next);
    let updated = sdk::host(
        "account.update",
        json!({ "expect": current["secret"], "secret": next, "public": public }),
    )?;
    if updated["updated"] != true {
        return Err(Error::http(409, "千问国际版令牌续期保存未确认，请重试").with_code("refresh_result_unconfirmed"));
    }
    Ok(access)
}

pub fn refresh() -> Result<String> {
    let record = record()?;
    let secret = record["secret"].clone();
    if refresh_of(&secret).is_empty() {
        return Err(Error::http(401, "千问国际版账号缺少 refresh_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    refresh_with_record(&record)
}

pub fn expiring(params: &Value) -> Result<bool> {
    let record = record()?;
    let secret = record["secret"].clone();
    let lead = sdk::expiring_lead(params, 300_000);
    let expires = secret["expiresAt"].as_i64().unwrap_or(0);
    Ok(expires > 0 && expires <= sdk::now() + lead && !refresh_of(&secret).is_empty())
}

pub fn is_auth_error(error: &Error) -> bool {
    error.status == Some(401)
        || error.code.as_deref() == Some("qwenintl_token_expired")
        || errors::classify(200, &json!({ "message": error.message }))["kind"] == "token_expired"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_credentials_json() {
        let raw = r#"{"baseUrl":"https://auth.qwen.ai","clientId":"qwen-desktop","tokens":{"access_token":"a.b.c","refresh_token":"r1","expires_in":900}}"#;
        let parsed = parse_input(raw).unwrap();
        assert_eq!(parsed["accessToken"], "a.b.c");
        assert_eq!(parsed["refreshToken"], "r1");
        assert_eq!(parsed["clientId"], "qwen-desktop");
    }

    #[test]
    fn identity_uses_user_id() {
        assert_eq!(identity(&json!({"userId":"358d"})).unwrap(), "qwen-intl-358d");
        assert!(identity(&json!({})).is_err());
    }
}
