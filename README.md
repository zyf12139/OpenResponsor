# OpenResponsor

一个测试性质的api代理软件：本地优先、跨平台的模型 API 网关与模型集中管理软件（Rust 实现）。

A local-first, cross-platform model API gateway and centralized model manager written in Rust.

> 当前进度：M0 工程底座 + M1 OpenAI-compatible 代理闭环 + M2 多提供商/多协议与虚拟模型路由。
> Web UI、限流/预算、桌面端等里程碑见会话规划 `plan.md` 与下文「当前范围」。

## 特性（M0–M2）

- **单一二进制 CLI**：`openresponsor init / doctor / serve / provider / model / virtual-model / key / usage`
- **双协议入口**：
  - OpenAI-compatible：`POST /v1/chat/completions`（流式 SSE + 非流式）
  - Anthropic Messages：`POST /v1/messages`（流式 SSE + 非流式）
  - `GET /v1/models` 统一返回规范模型与虚拟模型
- **上游适配**：OpenAI、通用 OpenAI-compatible（DeepSeek/OpenRouter/vLLM 等）、Anthropic、Ollama
- **跨协议转换**：OpenAI ↔ Anthropic 请求、响应与 SSE 流双向转换（文本、图片、工具调用、工具结果、停止原因、Token 用量、缓存 Token）
- **同协议透传优先**：保留未知 JSON 字段；流式响应逐 chunk 转发并自动注入 `stream_options.include_usage`（OpenAI 兼容）
- **虚拟模型与路由**：
  - 对客户端暴露别名（如 `coding`、`chat-fast`）
  - 策略：`failover`（按优先级故障转移，同优先级加权随机）、`weighted`（全部目标加权随机）、`round_robin`
  - 跨模型、跨提供商、跨协议故障转移
  - 目标级熔断（连续失败 3 次后冷却 30 秒，冷却后自动探测恢复）
- **凭据管理**：同一 Provider 多凭据按优先级排序；401/403/429/5xx/超时自动切换下一条凭据并冷却
- **能力检查**：按模型能力（`streaming`、`tools`、`vision`）过滤或拒绝请求；虚拟模型自动跳过不具备所需能力的目标
- **模型管理**：同步自动发现 + 手动添加/更新（`model update` 可修改能力、上下文窗口、最大输出、价格与启用状态），手动修改后标记为 `manual` 不被同步覆盖
- **安全基线**：默认仅监听 `127.0.0.1`；客户端 Key 仅存 SHA-256 哈希；上游凭据 ChaCha20-Poly1305 加密存储；默认不记录请求/响应正文
- **用量与成本**：记录 request log 与 usage（Token、缓存 Token、推理 Token、延迟、TTFT、成本 micros，支持缓存/输入/输出分项定价）
- **跨平台**：Windows / macOS / Linux；纯 Rust TLS（rustls）+ 内置 SQLite；无 OpenSSL 系统依赖

## 快速开始

```bash
# 1. 初始化数据目录、config.toml、数据库、master key 与 admin token
openresponsor init --data-dir ./data

# 2. 添加 OpenAI-compatible 提供商及其首个凭据（推荐用环境变量传密钥）
openresponsor --data-dir ./data provider add \
  --name deepseek --kind openai-compatible \
  --base-url https://api.deepseek.com/v1 \
  --api-key-env DEEPSEEK_API_KEY

# 3. 同步远端模型（模型发现）
openresponsor --data-dir ./data model sync --provider deepseek

# 4. 创建客户端 API Key（明文仅展示一次）
openresponsor --data-dir ./data key create --name dev --allowed-models "deepseek/*"

# 5. 启动网关（前台）
openresponsor --data-dir ./data serve

# 6. 调用代理（OpenAI 协议）
curl http://127.0.0.1:8787/v1/models \
  -H "Authorization: Bearer or_live_xxx"

curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{"model":"deepseek/deepseek-chat","messages":[{"role":"user","content":"hi"}]}'
```

### 使用 Anthropic 提供商

```bash
openresponsor --data-dir ./data provider add \
  --name claude --kind anthropic \
  --base-url https://api.anthropic.com/v1 \
  --api-key-env ANTHROPIC_API_KEY
# kind=anthropic 默认 auth-type=header、auth-header=x-api-key，并自动发送 anthropic-version: 2023-06-01

openresponsor --data-dir ./data model sync --provider claude

# 以 Anthropic 协议调用（也可通过 OpenAI 入口调用 claude/* 模型）
curl http://127.0.0.1:8787/v1/messages \
  -H "x-api-key: or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{"model":"claude/claude-sonnet-4-5","max_tokens":256,"messages":[{"role":"user","content":"hi"}]}'
```

任意入口协议可调用任意上游协议的模型（OpenAI 入口 ↔ Anthropic 上游、Anthropic 入口 ↔ OpenAI 上游），网关负责请求/响应/SSE 转换。

### 使用本地 Ollama

```bash
openresponsor --data-dir ./data provider add \
  --name ollama --kind ollama --base-url http://127.0.0.1:11434/v1
openresponsor --data-dir ./data model sync --provider ollama
```

### 为模型设置价格（用于成本统计）

发现的模型默认没有价格（成本记为未知）。可用 `model add` 手动添加带价格的模型，或用 `model update` 修改已有模型：

```bash
openresponsor --data-dir ./data model add \
  --provider deepseek --upstream-id deepseek-chat \
  --context-window 65536 --input-price 0.27 --output-price 1.10 --currency USD

openresponsor --data-dir ./data model update \
  --id claude/claude-sonnet-4-5 \
  --context-window 200000 --max-output-tokens 64000 \
  --input-price 3 --output-price 15 --cached-input-price 0.3 --vision true
```

### 虚拟模型与故障转移

```bash
# 1. 创建虚拟模型（策略：failover | weighted | round_robin）
openresponsor --data-dir ./data virtual-model add \
  --name coding --display-name "Coding" --strategy failover

# 2. 添加目标：priority 越小越先尝试；weight 为同优先级/加权策略下的权重
openresponsor --data-dir ./data virtual-model target-add \
  --virtual coding --model claude/claude-sonnet-4-5 --priority 1 --weight 3
openresponsor --data-dir ./data virtual-model target-add \
  --virtual coding --model deepseek/deepseek-chat --priority 2 --weight 1

# 3. 查看目标
openresponsor --data-dir ./data virtual-model targets --virtual coding

# 4. 客户端固定使用 model = "coding"
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{"model":"coding","messages":[{"role":"user","content":"hi"}]}'
```

行为说明：

- `failover`：先按 `priority` 升序分组；同优先级内按 `weight` 加权随机排序；某目标所有凭据/尝试失败后自动回退到下一目标。
- `weighted`：所有启用目标按权重随机排序后依次尝试。
- `round_robin`：每个请求按顺序轮转第一个目标，失败后尝试其余目标。
- 目标连续失败 3 次后进入 30 秒熔断（排序时移到末尾），冷却后自动探测；成功即清零。
- 能力过滤：请求要求流式/工具调用/视觉时，不具备对应能力的目标会被跳过；没有候选则返回 `capability_not_supported`。

## CLI 参考

| 命令 | 说明 |
|---|---|
| `init` | 初始化数据目录、`config.toml`、SQLite 数据库、master key、admin token |
| `doctor` | 检查配置、数据库、master key、admin token、监听配置；失败返回非零退出码 |
| `serve` | 前台启动代理服务，支持 Ctrl-C/SIGTERM 优雅关闭 |
| `provider add --name --kind --base-url [--auth-type] [--auth-header] [--header K=V] [--api-key-env V]` | 添加提供商（`--kind openai / openai-compatible / anthropic / ollama`），可选同时写入首个凭据 |
| `provider credential-add --provider --label [--api-key-env V] [--priority]` | 为已有提供商添加凭据（优先级数字越小越先尝试） |
| `provider list` / `provider test <name>` / `provider remove <name>` | 查看 / 测试远端模型列表 / 删除提供商（级联凭据、模型与路由目标） |
| `model sync [--provider]` | 从提供商发现模型并 upsert（不覆盖 `manual` 模型） |
| `model list [--provider]` | 查看模型目录 |
| `model add --provider --upstream-id [--context-window] [--input-price/--output-price/--cached-input-price]` | 手动添加模型与价格（货币单位/百万 Token） |
| `model update --id [--enabled] [--tools] [--vision] [--streaming] [--context-window] [--max-output-tokens] [--input-price/--output-price/--cached-input-price]` | 更新模型能力、价格、上下文与启用状态（标记为 `manual`） |
| `virtual-model add --name [--display-name] [--description] [--strategy failover\|weighted\|round_robin]` | 创建虚拟模型 |
| `virtual-model list` / `virtual-model remove <name>` | 列出 / 删除虚拟模型（级联目标） |
| `virtual-model target-add --virtual <name> --model <canonical> [--priority] [--weight]` | 添加路由目标 |
| `virtual-model targets --virtual <name>` | 查看目标列表（含 target id） |
| `virtual-model target-remove --virtual <name> --model <canonical>` | 移除路由目标 |
| `virtual-model target-update --id <target-id> [--priority] [--weight] [--enabled]` | 更新目标优先级/权重/启用状态 |
| `key create --name [--allowed-models a,b] [--rpm-limit] [--tpm-limit] [--concurrency-limit] [--scopes]` | 创建客户端 API Key（明文只显示一次） |
| `key list` / `key revoke <id-or-prefix>` | 列出 / 吊销 API Key |
| `usage summary` | 汇总请求数、Token、成本与估算次数 |

全局参数：`--data-dir <DIR>`、`--config <FILE>`、`--json`（脚本友好输出）。
所有密钥参数都支持 `--api-key-env <ENV>` 以避免出现在 shell 历史/进程列表中；`--api-key` 仅用于本地便利。

## 配置

引导配置位于 `<data-dir>/config.toml`（`init` 自动生成），示例见 `config.example.toml`。

优先级：`CLI > 环境变量 OPENRESPONSOR_* > config.toml > 默认值`。

| 变量 | 说明 |
|---|---|
| `OPENRESPONSOR_DATA_DIR` | 数据目录（`--data-dir` 优先） |
| `OPENRESPONSOR_LISTEN` | 监听地址，如 `127.0.0.1:8787` |
| `OPENRESPONSOR_ALLOW_REMOTE` | 非回环监听必须显式设为 `true` |
| `OPENRESPONSOR_LOG_LEVEL` / `OPENRESPONSOR_LOG_FORMAT` | 日志级别 / `pretty` 或 `json` |
| `OPENRESPONSOR_ALLOW_ANONYMOUS_LOCALHOST` | 允许回环无 Key 访问（默认关闭，仅本地开发使用） |
| `OPENRESPONSOR_MASTER_KEY` | base64url 编码的 32 字节 master key（`master_key_source = "env"` 或 `auto` 时生效） |

### 数据目录布局

```
<data-dir>/
├── config.toml            # 引导配置（可由 init 生成）
├── master.key             # 可选：文件方式保存的 master key（Unix 0600）
├── data/openresponsor.db  # SQLite（WAL）；控制面事实来源
└── logs/                  # 预留日志目录
```

`master_key_source`：

- `auto`（默认）：优先环境变量，其次 OS Keychain（Windows/macOS），否则本地 `master.key`。
- `env`：只从 `OPENRESPONSOR_MASTER_KEY` 读取（适合容器/CI）。
- `file`：只使用 `master.key`。
- `keychain`：只使用 OS Keychain（当前仅 Windows/macOS；Linux 请用 `file`/`env`）。

> 丢失 master key 后已加密的上游凭据不可恢复，需要重新添加凭据。

## HTTP API（M1/M2）

### `GET /v1/models`

需要 `Authorization: Bearer <client-key>` 或 `x-api-key: <client-key>`。返回已启用且被当前 Key 允许的模型：

- 规范模型：`id` 为 `<provider>/<upstream-model-id>`，包含能力、上下文窗口与来源。
- 虚拟模型：`id` 为虚拟模型名，含 `"is_virtual": true`、`strategy` 与 `targets`（`model`、`priority`、`weight`）。

### `POST /v1/chat/completions`（OpenAI-compatible 入口）

- 请求体为 OpenAI-compatible JSON；`model` 可以是规范模型 ID 或虚拟模型名。
- 请求中的 `model` 会被改写为提供商上游模型 ID（或经协议转换），未知字段在 OpenAI→OpenAI 直通路径中保留。
- 流式请求：上游返回 2xx 后立即逐 chunk 转发 SSE（同协议）或实时转换（跨协议）；OpenAI 兼容上游自动注入 `stream_options.include_usage = true`。
- 非重试错误（400/404/409/422 等）：同协议原样透传上游状态码与响应体；跨协议映射为入口协议错误格式。
- 所有响应带 `x-request-id`；成功响应带 `x-openresponsor-model`、`x-openresponsor-provider`。

错误格式：

```json
{"error": {"message": "...", "type": "...", "param": null, "code": "..."}}
```

### `POST /v1/messages`（Anthropic Messages 入口）

- 鉴权：`x-api-key: <client-key>` 或 `Authorization: Bearer <client-key>`。
- `model` 可以是规范模型 ID 或虚拟模型名；`messages` 必填；缺少 `max_tokens` 时默认 4096（仅同协议直通/上游为 Anthropic 时补齐）。
- 支持 Anthropic 内容块（text、image、tool_use、tool_result）、`tools`、`tool_choice`、`system`、`stop_sequences`、`stream`。
- 流式支持透传（上游为 Anthropic）或由 OpenAI 流实时转换为 Anthropic 事件（`message_start` / `content_block_*` / `message_delta` / `message_stop`）。
- 错误格式：

```json
{"type": "error", "error": {"type": "authentication_error", "message": "..."}}
```

### 跨协议映射

| OpenAI | Anthropic |
|---|---|
| `system`/`developer` 消息 | `system` 文本 |
| `tools[].function` | `tools[]`（`input_schema`） |
| `tool_choice: auto/required/none/function` | `auto / any / 省略 / tool` |
| `max_tokens` / `max_completion_tokens` | `max_tokens`（默认 4096） |
| `stop` | `stop_sequences` |
| `image_url`（data URL 或 http(s) URL） | `image`（`base64` 或 `url` source） |
| assistant `tool_calls` / `tool` 消息 | `tool_use` / `tool_result` 内容块 |
| `finish_reason: stop/length/tool_calls` | `stop_reason: end_turn/max_tokens/tool_use` |
| `usage.prompt_tokens` / `prompt_tokens_details.cached_tokens` / `completion_tokens` | `input_tokens` + 缓存 Token 合并 / `cache_read_input_tokens` / `output_tokens` |

不支持或无法等价表达的参数（如 OpenAI 专属的 `presence_penalty`、`response_format`、`stream_options` 发往 Anthropic 时）会自动丢弃，不中断请求。

### 健康检查

- `GET /healthz`：进程存活。
- `GET /readyz`：数据库可访问。

## 可靠性与重试

| 情况 | 行为 |
|---|---|
| 连接/超时/5xx/401/403/429（响应尚未提交） | 同目标切换下一条凭据，凭据进入冷却；该目标熔断计数 +1；同目标凭据耗尽后切换到下一路由目标（虚拟模型场景），全部失败时返回入口协议对应的错误 |
| 400/404/409/422/上下文超长 | 不重试；同协议原样透传上游错误，跨协议映射为入口协议错误 |
| 流已开始后上游断开或客户端断开 | 不重试；记录状态 502 或 499（`client_closed`） |
| 目标连续失败 3 次 | 熔断 30 秒；期间排序时移至末尾（若所有目标均熔断仍会尝试）；成功一次即恢复 |

- 请求体默认上限 10 MiB；连接超时 10s、读超时 120s、非流式总超时 600s（可在 `config.toml` 调整）。
- 优雅关闭：收到 Ctrl-C/SIGTERM 后停止接受新连接并等待在途请求完成。

## 安全说明

- 默认绑定 `127.0.0.1:8787`；绑定非回环地址需显式 `server.allow_remote = true`。
- 客户端 API Key 明文只在创建时展示一次；数据库只保存 SHA-256 哈希与前缀。
- 上游凭据使用 ChaCha20-Poly1305 AEAD 加密；日志与错误响应不包含凭据或请求正文。
- `--json` 输出不包含客户端 Key 明文（`key create --json` 除外，属于一次性展示）。
- 当前未实现管理面 Web/API，admin token 已生成并哈希存储，供后续里程碑使用。

## 当前范围与后续里程碑

已完成（M0 + M1 + M2）：

- Cargo workspace：`core / config / secrets / store / protocol / provider / router / usage / gateway / app / cli / testkit`
- 引导配置、环境覆盖、校验、平台数据目录、便携模式
- SQLite 迁移与 Repository：providers、credentials、models、virtual_models、route_targets、api_keys、request_logs、usage_records、audit_logs、settings
- AEAD 加密保险库、env/file/Keychain（Win/macOS）master key、API Key 生成与哈希
- OpenAI-compatible 与 Anthropic 双入口；OpenAI-compatible/Anthropic/Ollama 上游适配
- 同协议透传、OpenAI ↔ Anthropic 请求/响应/SSE 双向转换（含工具调用、图片、用量映射）
- 虚拟模型与目标管理；failover/weighted/round_robin；跨模型/提供商/协议故障转移；目标级熔断；凭据轮换与冷却
- 能力检查与目标过滤；模型目录同步、手动添加/更新与价格元数据；用量/成本/请求日志
- CLI、Mock 上游（OpenAI + Anthropic 协议）、单元测试与端到端集成测试、三平台 CI

尚未实现（M3+）：

- RPM/TPM/并发/预算限流
- Admin API/管理面鉴权、审计接口、Web UI、桌面端
- Gemini、Azure OpenAI、OpenAI Responses、Embeddings/Images/Audio 等端点
- 模型内置价格目录、日志保留清理任务、可观测性指标导出
- 更复杂的路由条件（按请求参数/上下文窗口选择目标）与参数级策略

设计细节与里程碑计划见会话规划文件 `plan.md`（不在仓库中）。

## 开发与测试

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

需要 Rust stable（建议 1.80+）。测试使用本地 Mock 上游（`openresponsor-testkit`，同时模拟 OpenAI 与 Anthropic 协议），不访问外网。

## 许可证

MIT
