# OpenResponsor

一个测试性质的api代理软件：本地优先、跨平台的模型 API 网关与模型集中管理软件（Rust 实现）。

A local-first, cross-platform model API gateway and centralized model manager written in Rust.

> 当前版本：`0.1.0`。版本唯一来源是根 `Cargo.toml` 的 `[workspace.package] version`；CLI `--version`/`about`、`/api/v1/status` 和 Settings 页面都读取同一版本。
>
> 当前进度：M0 工程底座 + M1 OpenAI-compatible 代理闭环 + M2 多提供商/多协议与虚拟模型路由 + M3 配额、管理 API 与可观测性 + M4 内嵌管理 Web UI 管理闭环 + M5 Responses、Gemini Provider、Azure OpenAI、Embeddings、Images、Audio Transcriptions、Audio Speech、Images edit/variations 与 Web Playground 第一切片 + M6 输入边界、日志脱敏、取消回归、保留清理、发布和升级校验 + M7 纯 Rust 桌面控制窗口。
> 更完整的协议语义与云端控制面能力等后续范围见会话规划 `plan.md` 与下文「当前范围」。

## 特性（M0–M7）

- **单一二进制 CLI**：`openresponsor init / doctor / serve / provider / model / virtual-model / key / usage`
- **协议入口**：
  - OpenAI-compatible：`POST /v1/chat/completions`（流式 SSE + 非流式）
  - OpenAI Responses：`POST /v1/responses`（非流式 + 基本流式 SSE）、`GET/DELETE /v1/responses/{id}`（API Key 隔离的状态读取/删除）
  - OpenAI Embeddings：`POST /v1/embeddings`（字符串/字符串数组输入）
  - OpenAI Images：`POST /v1/images/generations`（JSON 生成）
  - OpenAI Images edit：`POST /v1/images/edits`（multipart 编辑）
  - OpenAI Images variations：`POST /v1/images/variations`（multipart 变体）
  - OpenAI Audio Transcriptions：`POST /v1/audio/transcriptions`（multipart 转写）
  - OpenAI Audio Speech：`POST /v1/audio/speech`（JSON 音频生成）
  - Anthropic Messages：`POST /v1/messages`（流式 SSE + 非流式）
  - `GET /v1/models` 统一返回规范模型与虚拟模型
- **上游适配**：OpenAI、通用 OpenAI-compatible（DeepSeek/OpenRouter/vLLM 等）、Anthropic、Google Gemini、Ollama
- **跨协议转换**：OpenAI ↔ Anthropic 请求、响应与 SSE 流双向转换（文本、图片、工具调用、工具结果、停止原因、Token 用量、缓存 Token）
- **同协议透传优先**：保留未知 JSON 字段；流式响应逐 chunk 转发并自动注入 `stream_options.include_usage`（OpenAI 兼容）
- **虚拟模型与路由**：
  - 对客户端暴露别名（如 `coding`、`chat-fast`）
  - 策略：`failover`（按优先级故障转移，同优先级加权随机）、`weighted`（全部目标加权随机）、`round_robin`
  - 跨模型、跨提供商、跨协议故障转移
  - 目标级熔断（连续失败 3 次后冷却 30 秒，冷却后自动探测恢复）
- **凭据管理**：同一 Provider 多凭据按优先级排序；401/403/429/5xx/超时自动切换下一条凭据并冷却
- **能力检查**：按模型能力（`streaming`、`tools`、`vision`、`embeddings`、`images`、`audio`）过滤或拒绝请求；虚拟模型自动跳过不具备所需能力的目标
- **模型管理**：同步自动发现 + 本地版本化内置目录富化 + 手动添加/更新（`model update` 可修改能力、上下文窗口、最大输出、价格与启用状态），手动修改后标记为 `manual` 不被同步覆盖；未知模型保持 `discovered` 且不虚构价格
- **客户端配额**：每个 API Key 可配置 RPM、TPM、并发数、日/月成本预算、过期时间、作用域与允许模型；超限返回 429 和 `Retry-After`
- **管理 API**：`/api/v1/*` 提供 Provider、模型、虚拟模型、路由目标、API Key、用量、请求日志、审计、清理与配置导入导出
- **Responses 适配**：将 `input`、`instructions`、函数工具与模型参数转换为现有 Chat/Anthropic 路由请求，并将结果转换为 Responses envelope/event；支持 API Key 隔离的状态读取/删除；不支持的字段会返回带字段名的 400
- **Gemini 适配**：原生 `generateContent`/`streamGenerateContent`、文本/多轮消息、system instruction、函数声明、usage metadata 和上游错误映射；模型同步读取 Gemini `models` API 并保存为 `<provider>/<model>` 规范 ID
- **内嵌管理 Web UI（M4 管理闭环）**：仪表盘、首次向导、Provider 测试/同步/启停、凭据添加/删除与优先级/启停/过期编辑、模型编辑/启停、虚拟模型与路由目标 CRUD、API Key 限额/预算/过期编辑与吊销、用量/日志/审计、控制面导出/导入、观测数据清理、运行配置摘要；静态资源直接嵌入 Rust 二进制
- **内嵌 Playground（M5 第一切片）**：当前 tab 的客户端 API Key、`/v1/models` 模型选择、Chat Completions/Responses/Anthropic Messages 非流式与基本 SSE 流式请求、Images generations/edits/variations、Audio transcriptions/speech、工具定义与调用参数、请求预览、usage/耗时与鉴权/限流/unsupported 错误提示
- **桌面模型测试工作区（Model Testing / Model Test）**：直接调用现有客户端 API；连接测试按 Chat/Responses 路由使用兼容的 `max_tokens` 或 `max_output_tokens` 并限制为 1 个输出 Token，展示成功/失败、HTTP 状态、错误、耗时和实际 usage；图文聊天可选择 PNG/JPEG/GIF/WebP 图片，读取为受大小限制的 data URL 后与文本一起发送，显示文件名、预览、模型回答和原始响应。视觉能力取决于所选模型，连接测试仍可能产生费用。
- **统一桌面控制窗口（M7）**：纯 Rust `openresponsor-desktop` 在同一 eframe 窗口提供项目管理式布局：紧凑顶部状态条、可调宽度的垂直树形侧栏、中央工作区；Providers 卡片支持搜索、类型/健康过滤、排序、分组、连接/模型详情和最近测试/同步状态，Models 按 Provider → API/连接 → 模型所属 → 协议 → 模型分层折叠，Routing 使用拖拽画布与节点连线，Dashboard 聚合健康、就绪、用量、请求日志和路由目标状态，Settings 从右下角齿轮切换到主工作区，支持中文/English、优先图形模式、80–150% 缩放、API 基础 URL、监听地址和远程访问提示。侧栏默认约 244px，可拖动到 220–320px；拖到窄阈值或窗口空间不足时变成约 64px 的图标轨，主操作区保留至少 600px。宽度、收缩状态、语言、缩放、图形模式和非敏感连接偏好持久化；admin/client token 只保存在进程内存。外部浏览器仅作为可选辅助入口
- **可观测性**：管理 API 变更写入审计日志；`/metrics` 可选导出 Prometheus 指标；请求日志、用量与 Responses 状态支持查询和按保留天数清理；后台清理任务默认关闭，启用后不会清理审计日志

内置模型目录版本为 `builtin-1`，随二进制发布，不访问在线价格服务。它覆盖常见 OpenAI、Anthropic、Gemini 模型族以及严格按已知部署名匹配的 Azure OpenAI 条目；价格字段的单位是货币单位/百万 Token，当前目录只为少数明确价格写入 USD，其他条目标记为未知。目录应用只更新 `discovered`/`builtin` 模型，保留 `manual` 模型的全部修改。Azure deployment 名称通常是租户自定义值，未精确匹配目录时不会套用 OpenAI 价格或能力。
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

# 3a. 查看远端模型的本地目录匹配，并应用已知能力/价格
openresponsor --data-dir ./data model catalog probe --provider deepseek
openresponsor --data-dir ./data model catalog apply --provider deepseek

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

# 7. 打开内嵌管理 UI
# 浏览器访问 http://127.0.0.1:8787/，输入 `init` 输出的一次性 admin token
```

### Docker 运行

仓库提供 `Dockerfile` 和 `deploy/docker-compose.example.yml`。镜像使用
`Cargo.lock` 构建，内嵌 Web UI 与 SQLite migrations，不把数据、master key
或 API 凭据复制进镜像层；运行时使用非 root 用户。镜像默认仍只监听容器内的
`127.0.0.1:8787`。Compose 示例显式设置容器内监听为 `0.0.0.0:8787`，同时只把
主机的 `127.0.0.1:8787` 映射到容器：

```bash
docker compose -f deploy/docker-compose.example.yml build
docker compose -f deploy/docker-compose.example.yml run --rm openresponsor init
# 保存 init 输出的一次性 admin token
docker compose -f deploy/docker-compose.example.yml up -d
curl http://127.0.0.1:8787/healthz
```

数据、`config.toml` 和默认文件式 `master.key` 保存在
`openresponsor-data` named volume 中。使用 `OPENRESPONSOR_MASTER_KEY` 时，只从
容器运行环境注入同一个 base64url 32 字节密钥；不要把密钥写入 Dockerfile、
compose 文件、镜像构建参数或源码。完整的升级、备份/恢复、反向代理/TLS 和
systemd、launchd、Windows service 模板说明见
[`docs/deployment.md`](docs/deployment.md)。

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

任意入口协议可调用任意上游协议的模型（包括 OpenAI、Anthropic 与 Gemini 之间的转换），网关负责请求/响应/SSE 转换。

### 使用 Google Gemini 提供商

Gemini Provider 使用原生 Gemini REST API。默认使用 `x-goog-api-key` 传递凭据；凭据仍由本地加密保险库存储，不会写入日志或模型记录。

```bash
openresponsor --data-dir ./data provider add \
  --name gemini --kind gemini \
  --base-url https://generativelanguage.googleapis.com/v1beta \
  --api-key-env GEMINI_API_KEY

openresponsor --data-dir ./data model sync --provider gemini

curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{"model":"gemini/gemini-2.0-flash","messages":[{"role":"user","content":"hi"}]}'
```

当前 Gemini 适配支持文本、多轮消息、system instruction、基本函数工具、非流式与基本 SSE；图片/文件输入、结构化输出专属参数及其他未支持字段会返回明确的 `400 invalid_request`。

### 使用 Azure OpenAI 提供商

Azure OpenAI 使用资源 endpoint、deployment 名称和 `api-version` 构建上游请求，并默认通过 `api-key` header 发送凭据。Azure deployment 不是全局 OpenAI 模型目录，因此不会调用 `/models` 假装发现目录；请把 deployment 名称作为 `upstream_model_id` 手动添加模型。

```bash
openresponsor --data-dir ./data provider add \
  --name azure --kind azure_openai \
  --base-url https://my-resource.openai.azure.com \
  --api-version 2024-02-01 \
  --api-key-env AZURE_OPENAI_API_KEY

openresponsor --data-dir ./data model add \
  --provider azure --upstream-id my-gpt4o-deployment

curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{"model":"azure/my-gpt4o-deployment","messages":[{"role":"user","content":"hi"}]}'
```

Azure 复用现有 OpenAI-compatible chat、embeddings、images 和 audio 端点；请求会发送到 `/openai/deployments/{deployment}/{operation}?api-version=...`。模型同步/Provider 测试中的 Azure discovery 会返回明确提示，要求管理员手动添加 deployment。

### 使用 OpenAI Responses API

Responses 请求会复用现有 API Key、模型路由、配额、用量和凭据轮换。当前支持字符串或消息数组形式的 `input`、`instructions`、函数 `tools`、`tool_choice`、`parallel_tool_calls`、`max_output_tokens`、`temperature`、`top_p`、`metadata`、`user`、`reasoning`/`reasoning_summary`、`function_call`/`function_call_output`、`input_image`/`image_url` 图像内容和基本流式输出。图像 URL 支持 `https://` 或 `image/png`、`image/jpeg`、`image/webp`、`image/gif` 的 base64 data URL，`detail` 可为 `low`、`high` 或 `auto`；单个 data URL 限制为 8 MiB。响应会提供稳定的 `id`、`created_at`、`status`、`incomplete_details`、`output_text`、reasoning output item、`required_action` 以及 function call 的非流式和 SSE 事件 envelope。上游返回工具调用时，函数调用项会在参数完成后结束，Responses 顶层状态为 `incomplete` 且 `incomplete_details.reason` 为 `tool_calls`，并提供 `required_action.type = "submit_tool_outputs"` 及调用参数；OpenResponsor 不执行任意服务端工具，客户端应提交 `function_call_output` 并通过 `previous_response_id` 继续对话。发送 `execute_tools` 会得到明确的 400 拒绝：

可选的本地注册工具只保存名称、描述和 JSON Schema，不包含执行器。已注册工具产生 function call 时，`store: true` 的 Responses 会创建按 API Key 隔离的 `pending_approval` 运行；管理员可以通过 Admin API 或 CLI 批准/拒绝，管理员或该工具配置的 callback token 可以提交受控 JSON output。提交后的 output 可由同一 API Key 使用 `previous_response_id` 和空 `input` 同步续接消费，也可以通过 `POST /v1/responses/{response_id}/continue` 创建显式异步 continuation。客户端可以用 `GET /v1/continuations/{id}` 查询 `pending`/`running`/`completed`/`failed`/`cancelled`/`expired` 状态，并用 `POST /v1/continuations/{id}/cancel` 取消；同一 response/API Key 的重复创建是幂等的，跨 Key 查询返回 404。服务端只调度现有 Responses continuation，不自动运行 shell、脚本或任意代码。相关接口是 `GET/POST/PATCH/DELETE /api/v1/tools`、`GET /api/v1/tool-runs`、`POST /api/v1/tool-runs/{id}/approve|reject|output`。
```bash
curl http://127.0.0.1:8787/v1/responses \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "deepseek/deepseek-chat",
    "instructions": "Answer briefly.",
    "input": [{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],
    "max_output_tokens": 256
  }'
```

Responses 状态默认不保存；`store: true` 会在成功的非流式响应完成后保存规范化消息和 Responses envelope，流式响应只在完整收到上游结束事件后保存。保存记录按 API Key 隔离，支持同一 API Key 的 `previous_response_id` 链和字符串 `conversation`，跨 Key、过期或不存在的响应返回稳定的 `404 response_not_found`。对已保存响应，可以使用同一 API Key 调用 `GET /v1/responses/{id}` 读取原始 Responses envelope，或调用 `DELETE /v1/responses/{id}` 删除并得到 `response.deleted` 确认；其他 Key 不能读取或删除该响应。状态记录默认按 `logging.retention_days`（默认 30 天）保留，`openresponsor prune` 和 `POST /api/v1/maintenance/prune` 会同时清理过期响应状态；普通请求日志不会保存原始 Responses body。为避免把图片二进制写入状态，`store: true` 的消息历史会移除 inline data URL 图像，远程 `https://` 引用可以保留；图像输入、其他未实现字段以及无法安全转换到目标 Provider 的 reasoning 语义仍会返回明确错误，不会静默丢弃。

### 使用 OpenAI Embeddings API

Embeddings 复用现有 API Key、模型白名单、虚拟模型路由、凭据轮换、限流、预算、用量与请求日志。OpenAI-compatible Provider 的模型同步会把包含 `embedding` 的模型 ID 标记为 `embeddings` 能力，并从普通 Chat 路由中分离。

```bash
curl http://127.0.0.1:8787/v1/embeddings \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "deepseek/text-embedding-3-small",
    "input": ["first text", "second text"],
    "encoding_format": "float",
    "dimensions": 1536
  }'
```

当前支持 `model`、字符串或字符串数组形式的 `input`、`encoding_format`（`float`/`base64`）、正整数 `dimensions` 和字符串 `user`。其他字段、空输入、非字符串数组项与无效参数返回 `400 invalid_request`；Anthropic 与 Gemini Provider 不提供此 OpenAI-compatible 端点。

### 使用 OpenAI Images API

Images 生成复用现有 API Key、模型白名单、虚拟模型路由、凭据轮换、限流、预算、用量与请求日志。OpenAI-compatible Provider 的模型同步会把 `dall-e`、`image-generation`、`image_gen` 或 `imagen` 模型标记为 `images` 能力。

```bash
curl http://127.0.0.1:8787/v1/images/generations \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "openai/dall-e-3",
    "prompt": "A red kite over a lake",
    "n": 2,
    "size": "1024x1024",
    "quality": "standard",
    "style": "vivid",
    "response_format": "url",
    "user": "demo"
  }'
```

当前支持 `model`、`prompt`、`n`（1–10）、`size`、`quality`（`standard`/`hd`）、`style`（`vivid`/`natural`）、`response_format`（`url`/`b64_json`）和字符串 `user`。上游 `data[]` 中的 `url`、`b64_json` 与其他 OpenAI 字段会保留；未知字段、流式语义和不支持的 Provider 返回 `400 invalid_request`。

### 使用 OpenAI Images edit 与 variations API

Images edit 与 variations 使用 multipart/form-data，复用 API Key、模型白名单、虚拟模型路由、凭据轮换、限流、预算、并发、用量与请求日志。模型能力编辑中可以分别启用 `image_edit` 和 `image_variation`；图片字节与 prompt 正文不会写入日志。

```bash
curl http://127.0.0.1:8787/v1/images/edits \
  -H "Authorization: Bearer or_live_xxx" \
  -F "image=@source.png" \
  -F "mask=@mask.png" \
  -F "model=openai/dall-e-2" \
  -F "prompt=Replace the sky" \
  -F "n=2" \
  -F "size=512x512" \
  -F "response_format=b64_json"

curl http://127.0.0.1:8787/v1/images/variations \
  -H "Authorization: Bearer or_live_xxx" \
  -F "image=@source.png" \
  -F "model=openai/dall-e-2" \
  -F "n=2" \
  -F "size=512x512" \
  -F "response_format=url"
```

Edit 支持 `image`、`mask`（可选）、`prompt`、`model`、`n`、`size`、`response_format` 和 `user`；variation 支持 `image`、`model`、`n`、`size`、`response_format` 和 `user`。图片类型支持 PNG、JPEG、WebP、AVIF，空文件、未知字段、variation 的 `mask`、不支持的内容类型和超出请求体上限的请求返回明确的 `400`；上游 `data[]` 的 `url` 与 `b64_json` 会规范化保留。Anthropic 与 Gemini Provider 不提供这两个端点。

### 使用 OpenAI Audio Transcriptions API

Audio Transcriptions 复用现有 API Key、模型白名单、虚拟模型路由、凭据轮换、限流、预算、并发、用量与请求日志。模型同步会把 `whisper`、`transcri` 或 `speech-to-text` 模型标记为 `audio` 能力，并从 Chat 路由中分离。

```bash
curl http://127.0.0.1:8787/v1/audio/transcriptions \
  -H "Authorization: Bearer or_live_xxx" \
  -F "file=@sample.wav" \
  -F "model=openai/whisper-1" \
  -F "language=en" \
  -F "response_format=verbose_json" \
  -F "timestamp_granularities[]=segment"
```

当前支持 multipart 的 `file`、`model`、`language`、`prompt`、`response_format`（`text`/`json`/`verbose_json`/`srt`/`vtt`）、`temperature`（0–1）和 `timestamp_granularities`（`segment`/`word`，仅 `verbose_json`）。未知字段、空文件、无效参数和不支持的 Provider 返回明确的 `400 invalid_request`。

### 使用 OpenAI Audio Speech API

Audio Speech 复用现有 API Key、模型白名单、虚拟模型路由、凭据轮换、限流、预算、并发、用量与请求日志。模型同步会把 `tts-*`、`text-to-speech` 或 `speech_generation` 模型标记为 `audio` 能力，并从 Chat 路由中分离。

```bash
curl http://127.0.0.1:8787/v1/audio/speech \
  -H "Authorization: Bearer or_live_xxx" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "openai/tts-1",
    "input": "Hello from OpenResponsor",
    "voice": "alloy",
    "response_format": "mp3",
    "speed": 1.0
  }' \
  --output speech.mp3
```

当前支持 JSON 的 `input`、`model`、`voice`、`response_format`（`mp3`/`opus`/`aac`/`flac`/`wav`/`pcm`）和 `speed`（0.25–4）。成功响应透传上游音频字节并规范化常见 `audio/*` content-type；未知字段、无效参数和不支持的 Provider 返回 JSON `400 invalid_request`，音频响应正文不会写入请求日志。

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
  --name coding --display-name "Coding" --strategy failover \
  --min-context-window 32768 --provider-allow claude,deepseek

# 2. 添加目标：priority 越小越先尝试；weight 为同优先级/加权策略下的权重
openresponsor --data-dir ./data virtual-model target-add \
  --virtual coding --model claude/claude-sonnet-4-5 --priority 1 --weight 3
openresponsor --data-dir ./data virtual-model target-add \
  --virtual coding --model deepseek/deepseek-chat --priority 2 --weight 1 \
  --provider-deny legacy-provider

# 3. 编辑已有虚拟模型或目标的路由约束
openresponsor --data-dir ./data virtual-model update coding \
  --min-context-window 65536 --provider-allow deepseek --provider-deny legacy-provider
openresponsor --data-dir ./data virtual-model target-update \
  --id <target-id> --min-context-window 32768 --provider-allow deepseek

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
- 路由约束：虚拟模型和单个目标都可以设置 `min_context_window`、`provider_allow`、`provider_deny`。候选会先按这些约束过滤，再执行优先级、权重、轮询和熔断排序；`provider_deny` 优先拒绝目标，全部不满足时返回 `routing_constraints_no_match`。旧数据库中没有约束的对象保持原有行为。
- 管理 UI 的 Virtual models 页面提供这些字段的创建、编辑和显示；Admin API、CLI `--json` 输出以及控制面 `export`/`import` 都保留同样的约束对象。
- 路由目标还支持受限动态条件：`user` 精确匹配请求顶层 `user` 字符串，`max_tokens_min/max`、`temperature_min/max`、`top_p_min/max` 匹配请求参数范围，`context_window_min/max` 匹配候选模型上下文窗口。条件只允许这些白名单字段，拒绝未知 JSON 字段、脚本和表达式；配置范围必须有效。条件在 API Key 白名单、能力和静态路由约束之后、priority/weight/round-robin 与熔断排序之前执行。条件字段缺失时目标不匹配；类型、范围或冲突参数会返回 `invalid_route_condition_input`，全部目标不匹配时返回 `dynamic_route_conditions_no_match`，不会静默选择或绕过 failover/circuit-breaker。条件随 Admin API、CLI、UI 及控制面导出/导入持久化。
- 参数策略：虚拟模型和客户端 API Key 可设置 `max_tokens`、`temperature_min`/`temperature_max`、`top_p_min`/`top_p_max`。请求中的 `max_tokens`、`max_completion_tokens`、`max_output_tokens`、`temperature` 和 `top_p` 超出策略时会在路由前返回 `parameter_policy_violation`，不会静默改写请求；空策略保持旧行为。策略也会随控制面导出/导入并在 UI 中显示。

## CLI 参考

| 命令 | 说明 |
|---|---|
| `about` / `version` | 显示统一版本、可选构建元数据、解析后的数据目录、配置路径和 master key 来源；不显示 token 或密钥 |
| `init` | 初始化数据目录、`config.toml`、SQLite 数据库、master key、admin token |
| `doctor` | 检查数据目录、配置、数据库、SQLite schema、master key、admin token、监听配置；失败返回非零退出码 |
| `upgrade-check` | 在替换二进制前后检查本地状态、数据库迁移和配置兼容性；失败返回非零退出码 |
| `serve [--retention-cleanup-enabled] [--retention-cleanup-interval-secs N] [--retention-cleanup-on-start] [--retention-days N]` | 前台启动代理服务；可用命令行参数临时启用/配置后台清理，支持 Ctrl-C/SIGTERM 优雅关闭 |
| `provider add --name --kind --base-url [--auth-type] [--auth-header] [--api-version] [--header K=V] [--api-key-env V]` | 添加提供商（`--kind openai / openai-compatible / azure_openai / anthropic / ollama`），可选同时写入首个凭据 |
| `provider credential-add --provider --label [--api-key-env V] [--priority]` | 为已有提供商添加凭据（优先级数字越小越先尝试） |
| `provider list` / `provider test <name>` / `provider remove <name>` | 查看 / 测试远端模型列表 / 删除提供商（级联凭据、模型与路由目标） |
| `tool list` / `tool add --name --parameters [--callback-token-env]` / `tool remove <name>` | 管理本地工具名称与 JSON Schema；不执行工具代码 |
| `tool-run list` / `tool-run approve <id>` / `tool-run reject <id>` / `tool-run output <id> <json>` | 查看并处理受控工具审批运行；output 只接受已批准运行 |
| `model sync [--provider]` | 从提供商发现模型并 upsert（不覆盖 `manual` 模型） |
| `model catalog probe [--provider]` | 只调用 Provider 的模型列表接口，报告本地目录匹配，不发送用户 prompt |
| `model catalog apply [--provider]` | 应用版本化本地目录到已发现模型；跳过 `manual`，未知模型不写入价格 |
| `model list [--provider]` | 查看模型目录 |
| `model add --provider --upstream-id [--context-window] [--input-price/--output-price/--cached-input-price]` | 手动添加模型与价格（货币单位/百万 Token） |
| `model update --id [--enabled] [--tools] [--vision] [--streaming] [--context-window] [--max-output-tokens] [--input-price/--output-price/--cached-input-price]` | 更新模型能力、价格、上下文与启用状态（标记为 `manual`） |
| `virtual-model add --name [--display-name] [--description] [--strategy failover\|weighted\|round_robin] [--min-context-window] [--provider-allow a,b] [--provider-deny a,b] [--max-tokens] [--temperature-min/max] [--top-p-min/max]` | 创建虚拟模型、路由约束和参数策略 |
| `virtual-model update <name> [--display-name] [--description] [--strategy] [--enabled] [--min-context-window] [--provider-allow a,b] [--provider-deny a,b] [--max-tokens] [--temperature-min/max] [--top-p-min/max]` | 更新虚拟模型、路由约束和参数策略 |
| `virtual-model list` / `virtual-model remove <name>` | 列出 / 删除虚拟模型（级联目标） |
| `virtual-model target-add --virtual <name> --model <canonical> [--priority] [--weight] [--min-context-window] [--provider-allow a,b] [--provider-deny a,b] [--match-user] [--max-tokens-min/max] [--temperature-min/max] [--top-p-min/max] [--context-window-min/max]` | 添加路由目标、静态约束和受限动态条件 |
| `virtual-model targets --virtual <name>` | 查看目标列表（含 target id） |
| `virtual-model target-remove --virtual <name> --model <canonical>` | 移除路由目标 |
| `virtual-model target-update --id <target-id> [--priority] [--weight] [--enabled] [--min-context-window] [--provider-allow a,b] [--provider-deny a,b] [--match-user] [--max-tokens-min/max] [--temperature-min/max] [--top-p-min/max] [--context-window-min/max] [--clear-conditions]` | 更新目标优先级/权重/启用状态、约束和受限动态条件；传条件参数会替换整组条件 |
| `key create --name [--allowed-models a,b] [--rpm-limit] [--tpm-limit] [--concurrency-limit] [--daily-budget] [--monthly-budget] [--expires-at] [--scopes] [--max-tokens] [--temperature-min/max] [--top-p-min/max]` | 创建客户端 API Key（明文只显示一次；预算单位为货币单位，默认按 USD 展示） |
| `key list` / `key update <id>` / `key revoke <id-or-prefix>` | 列出 / 更新 / 吊销 API Key；`key update` 支持 `none` 清除数值限额和参数策略边界 |
| `usage summary` / `usage breakdown` | 汇总或按模型、API Key 分组显示请求数、Token 与成本 |
| `logs [--limit] [--api-key-id] [--model] [--status] [--since]` | 查询请求日志 |
| `audit [--limit] [--offset]` | 查询管理面审计日志 |
| `export [--output FILE] [--include-secrets]` / `import FILE` | 导出或导入控制面配置；默认不含提供商密钥和 API Key 校验值，使用 `--include-secrets` 才能在导入时恢复已有 API Key（仍不导出客户端明文） |
| `prune [--days N]` | 手动删除超过保留期的请求日志、用量明细和过期 Responses 状态；审计日志始终保留 |

全局参数：`--data-dir <DIR>`、`--config <FILE>`、`--json`（脚本友好输出）。
所有密钥参数都支持 `--api-key-env <ENV>` 以避免出现在 shell 历史/进程列表中；`--api-key` 仅用于本地便利。

管理 API 也提供 `POST /api/v1/model-catalog/probe` 和 `POST /api/v1/model-catalog/apply`，请求体可选 `{"provider":"name"}`。`probe` 是只读操作；`apply` 返回目录版本、匹配、更新、跳过手工模型和未知模型计数。

## 配置

引导配置位于 `<data-dir>/config.toml`（`init` 自动生成），示例见 `config.example.toml`。

优先级：`CLI > 环境变量 OPENRESPONSOR_* > config.toml > 默认值`。

可选的后台清理配置位于 `[logging]`：

```toml
[logging]
retention_days = 30
retention_cleanup_enabled = false
retention_cleanup_interval_secs = 86400
retention_cleanup_on_start = false
```

`retention_cleanup_enabled` 默认是 `false`，因此启动服务不会自动删除数据。启用后任务按固定间隔异步执行，不阻塞代理请求；`retention_cleanup_on_start = true` 会在启动后先执行一次。清理范围是 `request_logs`、`usage_records` 和过期 `response_states`，不会删除 `audit_logs`。保留期和间隔必须由配置或 `serve` 参数明确设置；`openresponsor prune --days N` 与 Admin 的 `POST /api/v1/maintenance/prune` 仍可随时手动触发。

| 变量 | 说明 |
|---|---|
| `OPENRESPONSOR_DATA_DIR` | 数据目录（`--data-dir` 优先） |
| `OPENRESPONSOR_LISTEN` | 监听地址，如 `127.0.0.1:8787` |
| `OPENRESPONSOR_ALLOW_REMOTE` | 非回环监听必须显式设为 `true` |
| `OPENRESPONSOR_LOG_LEVEL` / `OPENRESPONSOR_LOG_FORMAT` | 日志级别 / `pretty` 或 `json` |
| `OPENRESPONSOR_ALLOW_ANONYMOUS_LOCALHOST` | 允许回环无 Key 访问（默认关闭，仅本地开发使用） |
| `OPENRESPONSOR_MASTER_KEY` | base64url 编码的 32 字节 master key（`master_key_source = "env"` 或 `auto` 时生效） |

### 内嵌管理 Web UI（M4 管理闭环）

`[web] enabled = true`（默认）时，Gateway 在 `/` 提供管理 SPA，并在 `/assets/app.js` 和 `/assets/styles.css` 提供其静态资源。设置为 `false` 会让这些 UI 路由返回 404，不影响 OpenAI/Anthropic 代理或 `/api/v1/*` Admin API。

前端不引入 Node 工具链：源码位于 `crates/openresponsor-gateway/web/`，由 Gateway 使用 Rust `include_str!` 嵌入二进制。开发时直接编辑 HTML/CSS/JavaScript，然后运行 `node --check crates/openresponsor-gateway/web/app.js`、`cargo fmt --all`、`cargo test -p openresponsor-gateway` 或 `cargo build --workspace`；发布时只需分发现有 Rust 二进制。

UI 使用 `x-admin-token` 调用既有 Admin API。首次初始化请运行 `openresponsor init` 并保存一次性输出的 token；如果数据库中还没有 admin token，UI 会显示初始化提示。token 只保留在当前浏览器 tab 的 session storage，不写入源码，也不会由 Gateway 写入日志。Settings 页面显示有效监听、Web、metrics、匿名 localhost、请求体上限、日志保留期、后台清理启用状态、最近运行时间、删除计数、最近错误和 token 已配置状态，但不会显示 token 哈希。

Playground 页面使用独立的客户端 API Key，不会复用或发送 admin token。输入的客户端 Key 只保存在当前 tab 的 `sessionStorage`（`openresponsor.playgroundApiKey`），可用 Clear 按钮立即清除；prompt、工具定义、文件和响应只保留在当前页面内存中。Text、Images 和 Audio 三个 tab 复用同一个 client key，并通过同源 API 调用现有 `/v1` 端点。Images 支持 generations、edits、variations，使用 File input 和 FormData；Base64 图片默认以 data URL 预览，并提供复制和下载。Audio 支持 transcriptions 的文件、language、prompt、response_format，以及 speech 的 input、voice、response_format、speed；转写结果显示文本或 JSON，speech 结果提供播放器和下载。multipart 预览只显示字段与文件名/大小/type，不包含二进制；浏览器会先检查常见文件类型和单文件/图片+mask 的 10 MiB 默认限制，服务端较低的配置仍会返回明确的 413。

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

### 发布与部署

发布物包含 `openresponsor` 网关和可选的 `openresponsor-desktop` 统一桌面窗口；
管理 SPA 和 SQLite migrations 已经嵌入网关二进制，不需要 Node、静态资源目录或
外部数据库。Linux、macOS、Windows 分别分发对应平台的 release binary，并让每个平台的服务固定使用同一个
`--data-dir`。升级时先停止服务，备份完整数据目录，再替换二进制、运行
`upgrade-check` 和 `doctor` 并检查 `/readyz`；不要删除或重新生成 `master.key`。
`openresponsor about` 可显示版本、构建信息、实际数据目录和配置路径。

默认只监听回环地址。对容器或反向代理使用非回环监听时，必须同时设置
`server.allow_remote = true` 或 `OPENRESPONSOR_ALLOW_REMOTE=true`。网关本身不
提供 TLS 终止；生产部署应在受控网络中运行，并由 nginx、Caddy 或云负载均衡
终止 HTTPS、限制来源、正确转发 SSE，并设置足够的长连接和上游超时。服务模板
位于 `deploy/`，只提供配置示例，不会自动安装系统服务。更完整的操作步骤见
[`docs/deployment.md`](docs/deployment.md)。

发布前可用以下命令验证构建和本地运行状态：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --locked --release --bin openresponsor --bin openresponsor-desktop
node --check crates\openresponsor-gateway\web\app.js
openresponsor --data-dir ./data about
openresponsor --data-dir ./data upgrade-check
```

Windows 11 x64 本地发布构建会把桌面端、网关、运行说明和 SHA-256 校验文件直接放在
项目根目录，便于解压后从根目录运行；同一套文件也会复制到
`artifacts\windows-x64\` 供归档和发布：

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc --bin openresponsor --bin openresponsor-desktop
Copy-Item target\x86_64-pc-windows-msvc\release\openresponsor.exe, target\x86_64-pc-windows-msvc\release\openresponsor-desktop.exe .
New-Item -ItemType Directory -Force artifacts\windows-x64 | Out-Null
@'
OpenResponsor 0.1.0 - Windows x64

Files:
- openresponsor.exe: gateway CLI and local server.
- openresponsor-desktop.exe: desktop management and model testing window.
- README.txt: these local run instructions.
- SHA256SUMS.txt: SHA-256 checksums for both executables and README.txt.

Run these commands from the directory containing these files:
1. .\openresponsor.exe --data-dir .\data init
   Save the one-time admin token shown by the command.
2. .\openresponsor-desktop.exe --data-dir .\data --server-bin .\openresponsor.exe
3. Enter the admin token in the desktop Connection panel.

The desktop keeps admin and client keys in memory and does not write them to
the release directory. Provider charges may apply when testing or chatting.
'@ | Set-Content -Encoding utf8 README.txt
$releaseFiles = @("openresponsor-desktop.exe", "openresponsor.exe", "README.txt")
$hashLines = foreach ($file in $releaseFiles) {
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
    "$hash  $file"
}
$hashLines | Set-Content -Encoding ascii SHA256SUMS.txt
Copy-Item openresponsor-desktop.exe, openresponsor.exe, README.txt, SHA256SUMS.txt artifacts\windows-x64\
```

在项目根目录直接运行 `.\openresponsor.exe --data-dir .\data init` 保存一次性 admin token，
再运行 `.\openresponsor-desktop.exe --data-dir .\data --server-bin .\openresponsor.exe`。
`openresponsor.exe` 是网关 CLI/服务程序，`openresponsor-desktop.exe` 是桌面管理和模型测试窗口，
`README.txt` 提供独立运行说明，`SHA256SUMS.txt` 可用于核对两个可执行文件和 `README.txt` 的完整性。
`artifacts\windows-x64\` 保存这四个相同文件，供归档或上传 GitHub Release。
桌面窗口的 Management 与 Model Testing 页签共享同一个连接配置；admin token 和客户端
API Key 只在进程内存中使用，不写入源码、日志或发布目录。Settings 可切换中文/English
（默认中文）和 80/90/100/110/125/150% 常用缩放档位；缩放会立即作用于文字、控件和布局，
并在重启后恢复。Windows 桌面端会优先加载系统中的 Microsoft YaHei、DengXian、SimSun
或 Noto Sans CJK 作为中文字体回退；若系统没有可用字体，会保留内置字体并在状态栏明确提示
需要安装中文字体。仅语言、缩放、监听/API 地址、端口、数据目录、服务程序路径
等非敏感偏好会保存到操作系统用户配置目录。Overview 会自动刷新 `/healthz`、`/readyz`、
Admin status、Provider/route 状态、用量和最近请求，可暂停或选择 5/10/30/60 秒刷新间隔。
Model Testing 提供 `Connection test · minimal tokens` 和 `Text and image chat` 两种模式：
连接测试对 Chat 使用 `max_tokens: 1`、对 Responses 使用 `max_output_tokens: 1`，并显示
HTTP 状态、错误、耗时和上游返回的 usage；图文聊天可选择 PNG/JPEG/GIF/WebP 文件，
单图限制 5 MiB、请求 JSON 限制 8 MiB，桌面端会验证格式并显示预览后再发送 data URL。

Provider 卡片会按提供商类型、名称或 API 地址选择本地内置的彩色厂商 Logo；
支持 OpenAI、Anthropic、Google/Gemini、Azure、AWS/Bedrock、Mistral、Groq、
DeepSeek、阿里/通义、智谱、Ollama 和 OpenRouter，未知厂商使用 Provider 通用字标。
已识别厂商使用仓库内可审计、可离线渲染的 SVG 资源：`logos` 集合来自
`@iconify-json/logos` 1.2.21（CC0-1.0），智谱 Logo 来自
`@iconify-json/thesvg` 1.2.28（MIT）；来源和许可证记录在
`crates/openresponsor-desktop/assets/provider-logos/SOURCES.md`。SVG 通过
`egui_extras` 在本地加载，不下载 Logo、不使用 WebView；未知厂商回退到本地
Provider 图标和品牌色字标。卡片显示连接健康、
API 地址、凭据/模型数量、最近测试或同步结果，并提供编辑、测试、同步、启停
和添加模型操作。添加模型先从某个 Provider 卡片进入或在 Models 页选择 Provider，
再填写上游模型/部署 ID 和可选显示名称；保存通过既有 Admin API。

Models 的 Provider、API/连接、模型所属、协议和模型各层均显示计数并可折叠；
模型徽标还显示上下文、启用状态以及 chat、vision、reasoning、embedding、audio
等能力。Routing 面板保留原有 canonical model ID 拖拽和保存校验，同时展示
Provider、协议和能力信息。Settings 中的“优先图形模式”默认启用并持久化；
彩色厂商字标和本地图形按钮带工具提示，含义模糊或影响较大的操作仍保留文字。
左侧导航是纵向树形侧栏：一级是工作台、模型资源、路由编排、访问控制、观测运维、
系统设置等功能大类；二级是当前大类下的功能小类；三级提供连接测试、添加供应商、模型同步、
路由目标、筛选和设置快捷入口。侧栏独立滚动，右边缘分隔线可拖动调整 220–320px 宽度；
拖到窄阈值或窗口空间不足时切换为约 64px 的垂直图标轨，点击图标即可恢复。侧栏只负责选择，
Provider/Model 卡片、模型测试、路由和表单显示在剩余主操作区，主操作区至少保留 600px。
顶部只保留紧凑的
工作区标题、健康/管理员状态和连接、刷新、启停图标按钮；连接、设置和资源编辑都在
中央工作区内切换，支持返回、取消和保存。图标按钮、导航行、卡片和右下角设置在
鼠标悬停与键盘 focus 时显示对比明显的背景/描边/亮度变化，并提供功能名称和简短说明 tooltip。
关闭图形模式后恢复偏文字的布局。中文/English 切换、80/90/100/110/125/150% 缩放以及
中文字体回退均保留。

`upgrade-check` 会打开 SQLite 并执行内嵌 migrations，然后报告当前/最新 schema
版本、待处理或异常 migration；请在替换二进制前先做完整目录备份。需要跨数据目录
迁移时可另外使用 `openresponsor --data-dir ./old export --output control-plane.json`
和目标目录的 `openresponsor --data-dir ./new import control-plane.json`。默认导出不含
提供商密钥和可用的 API Key 校验值；`--include-secrets` 只应在受保护的迁移介质上使用，
并且不会导出客户端 API Key 明文。完整恢复仍应复制 SQLite、`config.toml` 和同一
master key；控制面导出/导入不能替代文件级备份。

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

### `POST /v1/responses`、`GET/DELETE /v1/responses/{id}`

- `POST` 支持 Responses 请求体和 `store: true` 状态保存；保存状态、`previous_response_id` 和 `conversation` 都绑定到当前 API Key。
- `GET` 返回保存时的 Responses envelope；`DELETE` 返回 `{"id":"...","object":"response.deleted","deleted":true}`。
- 读取或删除不存在、过期或属于其他 API Key 的状态均返回 `404` 和 `response_not_found`，不会暴露状态是否属于另一个 Key。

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

## 配额、管理 API 与可观测性（M3）

### API Key 限制

API Key 创建和更新时可以设置：

- `rpm_limit`：每分钟请求数，使用滑动窗口。
- `tpm_limit`：每分钟 Token 数。请求进入上游前按输入内容和 `max_tokens` 预留，响应结束后用实际用量结算；流式响应会一直占用并发槽位直到结束或断开。
- `concurrency_limit`：同时执行的请求数。
- `budget.daily_cost_micros` / `budget.monthly_cost_micros`：按 UTC 日/月统计已记录成本，单位是货币的百万分之一。
- `expires_at`、`scopes`、`allowed_models`：过期时间、作用域和模型白名单。

RPM、TPM、并发和预算超限均返回 HTTP 429。RPM/TPM/并发响应带 `Retry-After`；预算响应使用 OpenAI 的 `insufficient_quota` 或 Anthropic 的 `rate_limit_error` 错误类型。限流拒绝也会写入请求日志和内存指标。

### Admin API

管理 API 使用初始化时生成的 admin token，通过 `x-admin-token` 或 `Authorization: Bearer <admin-token>` 发送。管理 token 只保存哈希，不会出现在数据库导出或日志中。控制面导出默认不包含 API Key 校验值；使用 `include_secrets=true` 导出时会包含校验值，以便迁移时恢复同一客户端 Key，但仍不会包含客户端明文。

主要端点：

| 端点 | 说明 |
|---|---|
| `GET /api/v1/overview` | 控制面数量、用量汇总与分组统计 |
| `GET/POST/PATCH /api/v1/providers`、`DELETE /api/v1/providers/{name}` | Provider 列表、创建、启停与删除 |
| `POST/PATCH /api/v1/providers/{name}/credentials`、`DELETE /api/v1/providers/{name}/credentials/{id}` | 添加、编辑优先级/启停/过期时间与删除提供商凭据 |
| `POST /api/v1/providers/{name}/test`、`/sync` | 测试连接或同步模型 |
| `GET/POST/PATCH/DELETE /api/v1/models...` | 模型目录 CRUD |
| `GET/POST/PATCH/DELETE /api/v1/virtual-models...` | 虚拟模型与路由目标管理 |
| `GET/POST/PATCH /api/v1/keys...`、`POST /revoke` | 客户端 Key 管理；创建响应只返回一次明文 |
| `GET /api/v1/logs`、`/usage`、`/audit` | 请求日志、用量和审计查询 |
| `POST /api/v1/maintenance/prune` | 按天数手动清理请求日志、用量明细和过期 Responses 状态；不会删除审计日志 |
| `GET /api/v1/export`、`POST /api/v1/import` | 控制面 JSON 导出/导入 |
| `GET /api/v1/status` | 受保护的有效配置与运行状态摘要，包含后台清理任务状态，不返回 token 或密文 |

包含 `/` 的规范模型 ID 使用通配路径，例如 `PATCH /api/v1/models/mock/mock-model`；客户端也可以对路径段进行 URL 编码。

### Prometheus 指标

默认关闭指标端点。启用配置：

```toml
[metrics]
enabled = true
```

启用后，`GET /metrics` 仍需要 admin token。指标包括请求状态分类、在途请求、响应耗时、输入/输出/缓存 Token、成本、各类限流拒绝、活动流和熔断目标数量。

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
- Admin API 与 `/metrics` 仅使用 admin token 保护；admin token 只保存哈希。

## 当前范围与后续里程碑

已完成（M0 + M1 + M2 + M3 + M4 管理闭环 + M5 Responses、Gemini Provider、Embeddings、Images 与 Audio 第一切片）：

- Cargo workspace：`core / config / secrets / store / protocol / provider / router / usage / gateway / app / cli / testkit`
- 引导配置、环境覆盖、校验、平台数据目录、便携模式
- SQLite 迁移与 Repository：providers、credentials、models、virtual_models、route_targets、api_keys、request_logs、usage_records、audit_logs、settings
- AEAD 加密保险库、env/file/Keychain（Win/macOS）master key、API Key 生成与哈希
- OpenAI Chat、Responses、Embeddings、Images 与 Anthropic 入口；OpenAI-compatible/Anthropic/Gemini/Ollama 上游适配
- OpenAI Responses `/v1/responses`：非流式与基本 SSE、文本/多输入项/函数工具转换、API Key 隔离的保存/续接/读取/删除、鉴权与配额复用、明确拒绝未支持字段
- Gemini 原生 Provider：`models` 发现、`generateContent`/`streamGenerateContent`、文本/多轮/system instruction/函数工具转换、usage metadata、认证与错误映射
- OpenAI Embeddings `/v1/embeddings` 最小适配：单字符串/字符串数组、encoding format、dimensions、usage、模型能力发现、鉴权/路由/限流/预算/凭据轮换与错误透传
- OpenAI Images `/v1/images/generations`、`/v1/images/edits`、`/v1/images/variations` 最小适配：JSON 生成与 multipart 编辑/变体、mask、URL/base64 响应、模型能力发现、鉴权/路由/限流/预算/凭据轮换与错误透传
- Azure OpenAI 上游适配与本地 deployment 管理：deployment URL、`api-version`、`api-key` header，以及 chat/embeddings/images/audio 的 OpenAI-compatible 调用；Azure deployment 在本地控制面持久化并要求手动添加
- 同协议透传、OpenAI ↔ Anthropic 请求/响应/SSE 双向转换（含工具调用、图片、用量映射）
- 虚拟模型与目标管理；failover/weighted/round_robin；跨模型/提供商/协议故障转移；目标级熔断；凭据轮换与冷却
- 能力检查与目标过滤；模型目录同步、手动添加/更新与价格元数据；用量/成本/请求日志
- API Key 作用域、模型白名单、RPM/TPM/并发/日月预算与过期时间
- Admin API CRUD、admin token 鉴权、管理审计、请求日志/用量查询、保留期清理
- 控制面 JSON 导出/导入与 Prometheus 指标端点
- 本地注册工具元数据、按 API Key 隔离的 Responses 工具审批运行、管理员/受信任 callback output 提交、显式异步 continuation、状态查询/取消/过期与审计；不自动执行任意代码
- 路由约束与参数级策略：最小上下文窗口、Provider allow/deny，以及虚拟模型/API Key 的 `max_tokens`、temperature/top-p 边界；违反策略时明确拒绝，不静默改写请求
- 纯 Rust 统一桌面控制窗口：紧凑顶部状态条、可调宽度垂直树形侧栏与图标轨、Provider 卡片/分组、按 Provider 的模型资源面板、可拖拽虚拟模型路由画布、中央内嵌资源编辑、路由校验与保存、Management 与 Model Testing 同窗、连接测试和图文聊天、直接调用 Admin/客户端 API、本地 serve 启停、已运行服务连接、健康/status 检查，以及导航/按钮/卡片的 hover 与键盘 focus 视觉反馈；浏览器打开仅为辅助
- 内嵌管理 Web UI 静态壳、仪表盘、首次向导、Provider 测试/同步/启停、凭据添加/删除与控制项编辑、模型编辑/启停、虚拟模型与路由目标 CRUD、API Key 创建/编辑/吊销、用量/日志/审计、控制面导出/导入、观测数据清理、运行配置摘要与 admin token 连接状态提示
- CLI、Mock 上游（OpenAI + Anthropic + Gemini 协议）、单元测试与端到端集成测试
- M6 输入边界与凭据错误脱敏：请求 JSON 大小/嵌套深度限制、Admin 数值溢出拒绝、Provider 自定义敏感 header 脱敏、SSE 分块回归测试和客户端取消资源回收覆盖

尚未实现（M8+）：

- 自动执行器、审批策略编排和无需显式触发的自动续接（当前 continuation 必须由客户端调用 endpoint 或由受信任工作流显式调度）
- 更完整的 Azure 专属能力发现与 Azure 云端控制平面资源管理；当前 deployment 管理只修改本地配置和数据库
- 更复杂的路由条件（任意 JSONPath、脚本表达式、外部策略服务或基于未列白名单字段的动态选择）

设计细节与里程碑计划见会话规划文件 `plan.md`（不在仓库中）。

## 开发与测试

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
# 运行本地短时解析/转换/路由基准（不启动服务）
cargo run --release -p openresponsor-gateway --example m6_bench -- 10000
```

需要 Rust stable（建议 1.80+）。测试使用本地 Mock 上游（`openresponsor-testkit`，同时模拟 OpenAI 与 Anthropic 协议），不访问外网。

## 许可证

MIT
