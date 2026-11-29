# Tauri 迁移结果

## 结论

CraftDesk 的主进程已从 Electron/TypeScript 迁到 **Tauri v2 + Rust**，renderer 的 API 调用不变；界面已按宣传片改版，见 [UI_PROMO_REFRESH.md](UI_PROMO_REFRESH.md)。

| 项 | Electron 便携版（迁移前） | Tauri release（当前） |
|---|---:|---:|
| 分发文件 | 约 71.6 MB | **6.80 MB（6.48 MiB）** |
| 运行时 | 自带 Chromium + Node | 系统 WebView2 + Rust |
| 主进程 | 18,322 行 TypeScript | Rust（`src-tauri/src`） |
| IPC | 95 个 Electron invoke 通道 | 同一组通道，`api_invoke` 桥接 |
| 数据目录 | exe 旁 `data\`，不可写回退 `%APPDATA%\CraftDesk` | 相同 |
| 单实例 | 按数据目录加锁 | 按数据目录命名互斥量；不同便携目录可并存 |

体积从约 71.6 MB 降到 **6.80 MB（6.48 MiB）**，落在 4–9 MB 目标内。目标机器需要系统 WebView2（Win10/11 通常自带）。

## 已迁移

所有 95 个 `window.api` invoke 通道都已有 Rust 实现，不再返回“尚未移植”：

- **服务器**：导入 / 新建 / 更新 / 删除 / 排序 / 端口、目录识别、布局、启动 / 停止 / 强制结束 / 重启 / 自动重启、日志、EULA、启动脚本
- **进程**：stdin 指令、日志分级与 GBK 回退、Server List Ping、进程树内存统计、运行状态事件
- **文件 / 配置**：安全 `fs:*`、`server.properties`、配置文件枚举、备份 / 还原、回收站删除与守门
- **玩家**：ops / whitelist / banned / usercache、头像、玩家档案（playerdata NBT）、物品图标
- **扩展**：ZIP / 嵌套 jar 元数据、依赖关系、四类扩展扫描与启停、批量启停、删除守门
- **下载源**：Modrinth、Hangar、SpigotMC、CurseForge、MCDReforged、MC百科、Forge / NeoForge 安装器
- **跨服网络**：Velocity / BungeeCord / Waterfall 配置读写、网络导入、加入 / 移出、后端核对、拓扑、转发探测
- **世界地图**：region / NBT / PNG、多级瓦片、高度、在线玩家、RCON 开关、流式导出
- **环境**：Java 探测、Python 探测、MCDReforged init/config/启动脚本、Forge/NeoForge 官方安装器

## 验证

- `cargo test`：**179 项全过**。
- `cargo clippy --all-targets -- -D warnings`：通过（仅保留了迁移期的风格 lint 例外）。
- `npm run typecheck`：通过。
- `npm test`：22 个离线测试、725 项断言全过（验证的是保留的 Electron 参考实现，用于回归对照）。
- `npm run build`（Electron 参考实现）：仍可构建。
- `npm run tauri:build`：release exe **6.80 MB（6.48 MiB）**。
  相比改版前再压缩约 0.95 MB：`opt-level="z"`、移除未使用的 `futures-util` / `walkdir`、
  用 `ShellExecuteW` 替换 `tauri-plugin-opener`，并裁剪 Tauri 默认 features。
- 真机冒烟：
  - Java 探测找到 25 / 24 / 21 / 17 / 8，并写回设置。
  - 通过 Tauri 新建 Paper 1.21.11：下载 53 MB 核心、写 `server.properties` / `eula.txt` / `start.bat`。
  - 启动 Paper 进程、读取日志、停止并回收进程树。
  - Modrinth 搜索与版本列表、Paper / Vanilla 版本列表、备份创建、玩家列表、地图 info、拓扑等 IPC 实际返回。
  - 关闭应用时回收已启动的服务端进程。

## 已知差异 / 未联网验证

- 没有在真实 Forge/NeoForge 安装器、MCDReforged Python 环境、真实代理端网络上跑完整流程；这些模块有单元测试，但仍建议按真实环境回归。
- 地图导出用合成 region 验证了 PNG/重采样；没有用生产级大世界验证 32768 级导出的耗时与内存。
- 备份目录名使用 UTC 时间（Electron 用本地时间），仍唯一且可排序。
- 跨服桥接下载失败会降级为警告，不中断接入；这与原实现一致。
- Electron/TypeScript 主进程仍保留在 `src/main` 作为参考实现和测试基准；Tauri release 不包含它。

## 构建

```bash
npm install
npm run build:tauri-web
npm run tauri:build       # src-tauri/target/release/craftdesk.exe
```

便携分发复制 `craftdesk.exe`；首次运行在它旁边创建 `data\`。
目标机器需要 WebView2 Runtime。
