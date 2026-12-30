# agent2api-qwen-intl

千问国际版（[chat.qwen.ai](https://chat.qwen.ai)）的 Agent2API WASM 提供商插件，provider id 为 `qwen-intl`。

## 功能

- **登录**：OAuth 设备码授权（`auth.qwen.ai/api/oauth/device/code`，`scope=model:invoke profile:read`），也支持粘贴桌面端订阅凭据 JSON 或裸 `access_token`。
- **对话**：走 `https://api.qwen.ai/compatible-mode/v1/chat/completions` 原生 OpenAI 兼容 SSE 通道（Qwen 桌面端 / qwen-code CLI 实际使用的会员接口），支持：
  - 流式与非流式
  - 原生 `tools` / `tool_calls`
  - `reasoning_content`、`reasoning_effort`、`enable_thinking`
  - 多模态图片输入（宽高需 ≥ 10 像素）
  - 百万上下文
- **自动续期**：`POST https://auth.qwen.ai/api/oauth/token`（`grant_type=refresh_token`），提前 5 分钟续期并 CAS 回写账号。
- **模型**：`qwen4-max`、`qwen3.8-max`、`qwen3.8-flash`，另有 `qwen-intl-*` 前缀别名。

> 不走 `chat.qwen.ai/api/v2/chat/completions`：那条网页端接口会触发 aliyun WAF（`RGV587` / `FAIL_SYS_USER_VALIDATE`）挑战，纯 HTTP 无法稳定调用。

## 重要：两个会伪装成「会员不足」的坑

`api.qwen.ai/compatible-mode/v1` 把下面两类问题统一回成
`403 membership required: upgrade your plan`，**与会员等级无关**：

1. **参数越界**：`temperature ≥ 2`、`top_p > 1`、`presence/frequency_penalty > 2`、`n > 1`、
   `response_format=json_object`、图片宽或高 < 10 像素。
   插件已把参数夹回 `temperature ≤ 1.0`、`top_p ≤ 0.95`、`penalty ∈ [-2, 2]`、`n=1`，
   并把 `json_object` 改写成 `json_schema`；图片尺寸过小时直接返回可操作的 400。
2. **设备凭据类型不对**：用 `qwen-code-cli` 的设备令牌调用会员通道，**任何请求**都是这条 403；
   `qwen-desktop` 的令牌才正常。插件默认用 `qwen-desktop` 申请设备码并续期。

## 构建

需要 Rust（`wasm32-unknown-unknown` target）。Windows 上使用 GNU 工具链：

```powershell
cargo +stable-x86_64-pc-windows-gnu test
cargo +stable-x86_64-pc-windows-gnu build --release --target wasm32-unknown-unknown
```

产物：`target/wasm32-unknown-unknown/release/agent2api_wasm_qwen_intl.wasm`。

## 打包

扁平结构（zip 根目录即以下文件）：

```
pack.json
wasm.json
qwen-intl.wasm
assets/logo.svg
LICENSE
```

在 Agent2API 面板「插件 → 本地安装」上传该 zip，或调用 `POST /api/plugins/install`。

## 登录方式

1. **浏览器设备授权**：面板点「浏览器设备授权」，插件返回 `https://chat.qwen.ai/device?user_code=XXXX-XXXX`。
   在已登录 chat.qwen.ai 的浏览器打开并确认，插件自动轮询换票（默认 `qwen-desktop` client）。
2. **粘贴订阅令牌**：粘贴 `access_token`，或 Qwen 桌面端凭据文件全文
   `~/.qwen-desktop/users/<用户id>/home/subscription_credentials.json`（含 `tokens.access_token` / `tokens.refresh_token`）。

## 使用

同名模型在多个 provider 间共享时，网关会按账号优先级选路。要确保命中本插件，
用带前缀的别名 `qwen-intl-qwen3.8-max` / `qwen-intl-qwen4-max` / `qwen-intl-qwen3.8-flash`，
或建一把只允许 `qwen-intl` 的网关 Key。

```bash
curl http://127.0.0.1:3065/v1/chat/completions \
  -H "Authorization: Bearer sk-a2a-..." \
  -H "Content-Type: application/json" \
  -d '{"model":"qwen-intl-qwen3.8-max","messages":[{"role":"user","content":"只回答两个字：通过"}],"stream":false}'
```

## 许可

AGPL-3.0-only。SDK 来自 Agent2API 官方 wasm SDK。
