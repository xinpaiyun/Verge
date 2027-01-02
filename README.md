# Verge 临界

本地模型统一调度守护进程 + 桌面控制台。

Verge 在本地拉起各个推理引擎（Strata、Tela、llama.cpp、ComfyUI、Xinference……），
对外只暴露一个 OpenAI 兼容入口 `/v1`；换模型时自动排队等 GPU 空闲，空闲久了自动
释放显存，还能在控制台里直接检测引擎、一键下载安装。

```
客户端 ──► http://127.0.0.1:11435/v1/chat/completions
                 │
                 └──► Verge 调度器 ──► 当前模型所属引擎进程 ──► 结果
```

## 特性

- **统一入口**：`/v1/chat/completions`、`/v1/embeddings` 等 OpenAI 风格接口，转发到当前加载的模型
- **GPU 调度**：切模型时排队等显存，超时或取消都可控（`/api/queue`）
- **自动释放**：引擎空闲超过 `idle_timeout_secs` 自动停掉，把显存还回来
- **跨进程 GPU 锁**：配置目录下的 `gpu.lock`，开发和安装版两个实例不会同时抢同一块卡
- **引擎检测**：自动判断引擎装没装、控制台里显示可执行文件路径
- **一键安装**：内置下载 → SHA256 校验 → 解压 → 落地 → 写安装记录的完整流程
- **安装目录可自定义**：几十上百 MB 的引擎包放到别的盘，磁盘占用一目了然
- **桌面控制台**：Tauri 应用，模型 / 引擎 / 运行日志三个页签，SSE 实时刷新

## 快速开始

### 构建

```bash
cargo build -p verged            # 守护进程
cargo build -p verge-desktop     # 桌面控制台
```

> Windows 上 `cargo` 可能不在 PATH 里，先 `export PATH="$HOME/.cargo/bin:$PATH"`。

### 跑守护进程

```bash
cargo run -p verged -- --help
```

```
选项:
  -c, --config <目录>   配置目录（默认 ~/.verge/config，可用 VERGE_CONFIG_DIR 覆盖）
      --host <地址>     监听地址（默认 127.0.0.1）
  -p, --port <端口>     监听端口（默认取 models.toml 的 settings.api_port，被占用时自动改用空闲端口）

环境变量:
  VERGE_CONFIG_DIR      配置目录
  VERGE_INSTANCE        dev / installed，显式指定实例类型
  RUST_LOG              日志级别（默认 info）
```

第一次启动会在配置目录里释放默认的 `models.toml` 和 `engines/*.toml`。
`models.toml` 只在不存在时创建，不会覆盖你改过的内容。
默认监听 `127.0.0.1`，不对外网开放。

### 跑桌面控制台

```bash
cargo run -p verge-desktop
```

桌面端内嵌了一份 API 服务，界面在 `apps/desktop/ui`（原生 HTML/JS，没有前端构建步骤）。
界面自带浅色 / 深色两套主题：默认跟随系统外观，右上角那个月亮 / 太阳按钮可以手动切换，选择会记在浏览器的 localStorage 里。

想打安装包（NSIS，当前用户安装，中文界面）需要 Tauri CLI：

```bash
cargo install tauri-cli
cd apps/desktop/src-tauri && cargo tauri build
```

## 配置

### 配置目录

默认 `~/.verge/config`（Windows 上是 `C:\Users\<你>\.verge\config`），结构：

```
~/.verge/config/
├── models.toml            全局设置 + 模型清单
├── engines/               每个引擎一个文件
│   ├── strata.toml
│   ├── tela.toml
│   └── ...
├── managed/               引擎安装目录（默认位置，可改）
│   └── <引擎 id>/
│       ├── verge-engine.json   安装记录（版本、来源、sha256…）
│       └── ...                 引擎本体
└── gpu.lock               跨进程 GPU 锁
```

`models.toml` 里改了东西，在控制台点「重载配置」或 `POST /api/reload` 即可生效。

### models.toml

```toml
[settings]
vram_budget_mb = 8192        # 显存预算，模型预估超过就拒绝加载；0 = 不限制
idle_timeout_secs = 180      # 引擎空闲多久自动释放 GPU
acquire_timeout_secs = 600   # 切换模型时等 GPU 空闲的超时
api_port = 11435             # 保持 11435 = 跟随实例默认端口（开发 11435 / 安装 11436）
install_dir = "D:/AI/engines" # 引擎安装目录，留空 = <配置目录>/managed

[[models]]
id = "qwen2.5-7b-instruct"
name = "Qwen2.5 7B Instruct (Q4_K_M)"
engine = "llama-cpp"         # 对应 engines/<id>.toml
capability = "text"
path = "~/models/qwen2.5-7b-instruct-q4_k_m.gguf"
vram_mb = 5200
aliases = ["qwen7b", "qwen"]
params = { ctx_size = 4096 }  # 引擎默认参数，可被覆盖
```

### engines/\<id\>.toml

```toml
id = "strata"
name = "Strata"
capabilities = ["text"]
protocol = "openai"          # openai / comfyui / custom
command = "strata"           # 命令名（走 PATH 或安装目录）或完整路径
args = ["launch", "--model-path", "{model_path}", "--access", "local",
        "--port", "{port}", "--yes", "--no-tui"]
cwd = "{install_dir}"        # 工作目录
health_path = "/v1/models"   # 就绪探针；留空则只探端口连通
shared = false               # true = 该引擎下所有模型共用一个进程

[install]                    # 可选，见下一节
version = "0.1.101"
binary = "bin/strata.cmd"
```

参数里的占位符：`{host}` `{port}` `{model_path}` `{model_dir}` `{model_id}`
`{model_name}` `{install_dir}` `{param.xxx}`（取模型或引擎的同名参数）。

默认引擎文件由程序释放。改过的文件不会被覆盖，升级版模板只在文件还是原样时才会替换。

## 引擎检测与一键安装

### 检测

控制台「引擎」页会显示每个引擎的状态：

- `未找到可执行文件` —— 引擎没装
- `已安装 v0.1.101` —— 装好了，附带安装时间和占用空间
- 卡片底部显示解析到的可执行文件路径

判定顺序是：**先看安装目录，再退回系统 PATH**；工作目录不存在也算不可用。

### 一键安装

引擎配置里带 `[install]` 段的，控制台就会出现「安装 / 重新安装」按钮，流程是：

1. 按当前平台（`windows-x86_64` / `linux-x86_64` / `macos-arm64` …）解析下载地址
2. 下载归档到安装目录，同时算 SHA256，边下边校验
3. 校验不通过就删掉文件、不留任何东西
4. 解压到临时目录，按 `binary` 找主程序（找不到就按文件名 / 命令名兜底）
5. 把旧的挪走、新的换上，写一份 `verge-engine.json` 安装记录
6. 装完自动重载目录，引擎立刻变成「已安装 / 可用」

```toml
[install]
version = "0.1.101"
binary = "bin/strata.cmd"    # 主程序在归档里的相对路径
format = "zip"               # zip | raw（raw = 单个可执行文件，不解压）
notes = "下载后校验 SHA256 再解压到 Verge 托管目录。"

[install.platforms.windows-x86_64]
repo = "Niko1221/Strata"     # 或直接写 url，两者填了 url 优先
tag = "v0.2.49"
asset = "strata-control-{version}-windows-x86_64.zip"
sha256 = "87fcadd82587b9bed9c2e545f2b4bb9603f27fa854128781a3ca889fc933f4e5"
size = 64590380              # 仅用于展示体积
```

目前内置一键安装的引擎：

| 引擎 | 来源 | 体积 | 主程序 |
| --- | --- | --- | --- |
| Strata | [Niko1221/Strata](https://github.com/Niko1221/Strata) v0.2.49 | 61.6 MiB | `bin/strata.cmd` |
| Tela | [sfumato-ai/tela](https://github.com/sfumato-ai/tela) v0.6.4 | 795.6 MiB | `bin/tela.exe` |

其余引擎（llama.cpp、ComfyUI、Forge 等）需要手动装。装好之后 Verge 才能找到它：
要么把可执行文件放进 `PATH`，要么在 `engines/<id>.toml` 里把 `command` 写成绝对路径
（支持 `~`）；`cwd` 指向的目录也得存在，否则仍判定为不可用。

### 安装目录

引擎包动辄几百 MB，装哪台盘由用户定。控制台「引擎」页顶部有安装目录卡片：

- 点「选择目录…」弹出系统原生的文件夹选择器挑一个位置；「用默认」改回默认目录
- 也可以直接调接口改：`POST /api/settings {"install_dir": "D:/AI/engines"}`
- 绝对路径直接用；相对路径按配置目录解析；留空回到 `<配置目录>/managed`
- 卡片上能看到当前目录、已占用空间、已装引擎明细、待安装的下载体积
- 目录建不出来会当场报错，而不是等到安装时才失败

改目录只影响之后新装的引擎，已经装好的不会自动搬走。

## HTTP API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/health` | 健康检查 |
| GET | `/v1/models` | 当前可用模型 |
| GET | `/api/status` | 状态总览（显存、队列、模型/引擎数） |
| GET | `/api/models` | 模型清单 |
| GET | `/api/engines` | 引擎清单 + 安装状态 + 安装目录信息 |
| POST | `/api/models/{id}/load` | 加载模型（会排队等 GPU） |
| POST | `/api/models/{id}/unload` | 卸载模型，释放 GPU |
| POST | `/api/engines/{id}/stop` | 停掉引擎进程 |
| POST | `/api/engines/{id}/install` | 一键安装引擎，body `{"force": false}` |
| POST | `/api/settings` | 改设置，目前是 `{"install_dir": "..."}` |
| GET | `/api/logs` | 当前引擎的运行日志（`model_id` + `lines`） |
| POST | `/api/reload` | 重载配置 |
| GET | `/api/queue` | 排队情况 |
| POST | `/api/queue/{id}/cancel` | 取消排队 |
| GET | `/api/events` | SSE：`status` / `running` / `queue` / `install` |
| ANY | `/v1/{*path}` | OpenAI 兼容入口 |
| ANY | `/proxy/{engine_id}/{*path}` | 透传引擎原生 API（ComfyUI 等） |

一键安装是异步的：接口立刻返回，进度通过 SSE 的 `install` 事件推送，阶段有
`downloading` / `verifying` / `extracting` / `done` / `failed`。

## 统一入口用法

```bash
curl http://127.0.0.1:11435/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"qwen","messages":[{"role":"user","content":"你好"}]}'
```

`model` 可以用模型 id，也可以用 `aliases` 里的别名。没加载模型时会自动把模型拉起来
（必要时排队等 GPU）；不写 `model` 时按请求路径推断能力（`/v1/chat/completions` → 文本、
`/v1/embeddings` → 向量检索），优先用正在跑的那个，其次挑第一个匹配能力的模型。

## 发布与升级

版本号写在两处，发布时一起改：

- `Cargo.toml` → `[workspace.package] version`
- `apps/desktop/src-tauri/tauri.conf.json` → `version`

打 NSIS 安装包（当前用户安装，中文界面，不需要管理员）：

```bash
cd apps/desktop/src-tauri && cargo tauri build --bundles nsis
```

产物在 `target/release/bundle/nsis/Verge_<版本>_x64-setup.exe`，直接运行就是安装 / 升级：
同一个 identifier 的新版会覆盖旧版，**配置目录 `~/.verge/config` 不受影响**。

装好之后：

- 程序落在 `%LOCALAPPDATA%\Verge\`
- API 端口自动切到 **11436**（安装实例）；源码里跑的开发实例用 11435，两个不撞
- 两类实例共用同一份 `~/.verge/config`，开发时配好的模型装好后直接能用
- 同时抢 GPU 由 `gpu.lock` 兜底

> 只想跑源码、不打安装包时，直接 `cargo run -p verge-desktop` 即可。

## 开发

```bash
cargo test -p verge-core          # 单元测试 + 调度/GPU 锁集成测试
cargo build --workspace            # 全量构建
```

目录：

```
crates/core/        库：配置、调度器、引擎管理、安装器、HTTP API
  defaults/         内置的 models.toml 和引擎模板
crates/daemon/      守护进程二进制 verged
apps/desktop/       Tauri 桌面端
  ui/               控制台界面（原生 HTML/JS/CSS）
```

控制台的设计令牌（中性灰底 + 强调色 + 4pt 间距栅格）参考了 Strata 的界面，
字形用 Outfit（SIL OFL 1.1，许可证在 `apps/desktop/ui/fonts/OFL.txt`）。

## 已知限制

- 一键安装目前只支持 `zip` 归档和单个可执行文件（`raw`）；Strata 的 Linux / macOS
  发行包是 `tar.gz`，暂时只能手动装
- 引擎的 Windows `.cmd` / `.bat` 启动脚本会通过 `cmd.exe /C` 拉起
- 控制台界面只监听 `127.0.0.1`，没有鉴权，别把它暴露到公网
- 显存占用是按模型配置里的 `vram_mb` 预估的，不读真实显存占用
