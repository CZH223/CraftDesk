# Rust 后端架构（迁移中）

目标：把 Electron 主进程的 18K 行 TypeScript 迁到 Rust，保留 `window.api` 的 95 个 invoke 通道，
最终 release exe 控制在 **4–9 MB**。

## 深模块划分

| 模块 | 接口职责 | 不放进接口的东西 |
|---|---|---|
| `store` | `craftdesk.json` 的读取、默认值合并、原子写入 | 服务器字段的业务含义 |
| `layout` | 从 `ServerConfig` 解析出核心目录、MCDR 目录、模组/插件/配置文件位置 | 进程启动、扫描扩展 |
| `importer` | 目录 → `DetectedServer`（类型、版本、端口、脚本、核心） | 真正启动服务端 |
| `server_manager` | 进程生命周期、日志行、运行时状态、Ping、统计 | IPC 序列化、窗口 |
| `files` | root + rel 的安全文件操作 | 具体面板布局 |
| `properties` | 保留注释与顺序的 server.properties 读写 | 界面元数据 |
| `players` | ops / whitelist / banned / usercache 合并 | 头像与皮肤下载 |
| `item_assets` | 服务端 mods jar + 本机 Minecraft 贴图索引、模型解析与缓存 | 下载源、界面占位 |
| `zip` / `extmeta` / `relations` / `plugins` | jar 内元数据 → 统一扩展列表 + 依赖关系 | 下载源 |
| `registry` / `sources` / `mod_sources` | 五个下载源统一成 `RegistryHit` / `RegistryVersion` | 安装到磁盘（downloader） |
| `velocity` / `bungee` / `proxy_config` | 两种代理端格式的按行读写 | 网络拓扑判断 |
| `network` / `network_join` / `topology` | 代理端目录扫描、后端找回、加入/移出网络、拓扑 | 进程状态（由 `server_manager` 提供） |
| `nbt` / `png` / `worldmap` | region / NBT / PNG / 多级地图渲染 | 瓦片缓存与 IPC |
| `map_service` / `map_export` | 地图查询、瓦片缓存、导出规划与流式 PNG | region 解析细节 |
| `rcon` / `positions` | RCON 协议与玩家坐标 | 地图镜头 |
| `downloader` / `installers` / `python` / `mcdr` | 核心下载、Forge 安装器、Python/MCDR 环境 | 版本表 UI |

`api.rs` 只做三件事：解析参数、调用模块、把结果包成 `{ ok, data | error }`。
领域模块不得 import Tauri；唯一的例外是 `server_manager`，它需要 `AppHandle` 推送 log/status/stats 事件。

## 数据流

```
renderer window.api
  → invoke("api_invoke", { channel, args })
  → api::dispatch
  → 领域模块
  → serde_json::Value { ok: true, data }
```

进程事件：

```
server_manager
  → app.emit("log", [id, LogLine])
  → app.emit("status", [id, ServerRuntime])
  → app.emit("stats", { [id]: { mem, cpu } })
  → app.emit("servers:changed", [])
```

## 已全部移植（可运行）

- `portable`, `store`, `model`, `util`, `files`, `properties`, `layout`, `importer`
- `json` / `proxy` 元数据
- `server_manager`（启动/停止/强制结束/重启/日志/Ping/统计/自动重启）
- `java`（探测与版本规则）、`startscript`
- `players`, `removal`, `rcon`, `positions`
- 核心 IPC：设置、服务器列表/导入/更新/删除/排序/端口、启停、日志、EULA、
  `fs:*`、`props:*`、`layout:get`、`java:*`、窗口控制

## 已完成接入

- `nbt` / `png` / `worldmap`
- `zip` / `extmeta` / `relations` / `plugins`
- `velocity` / `bungee` / `proxy_config` / `proxy_setup` / `network`
- `configs` / `backups` / `icons` / `images` / `avatars`
- `downloader` / `installers` / `python` / `mcdr`
- `registry` / `sources` / `mod_sources` / `mcmod`
- `network_join` / `topology` / `backends` / `forwarding`
- `player_details` / `map_service` / `map_export`


## 验证门槛

```bash
cd src-tauri && cargo test && cargo clippy --all-targets -- -D warnings
npm run typecheck
npm test
npm run tauri:build
```

release exe 必须 ≤ 9 MB；当前完整版本 **6.80 MB（6.48 MiB）**。
