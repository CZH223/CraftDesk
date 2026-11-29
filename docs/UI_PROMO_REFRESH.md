# 界面改版（对齐宣传片）

参考 `视频/CraftDesk-Promo.mp4` 的画面与动效，把 renderer 调整为「黑绿玻璃 + 荧光绿操作点」的视觉语言。
只改表现层与少量交互结构，95 个 IPC 通道和 Rust 后端行为不变。

## 设计变量

| 变量 | 值 | 用途 |
|---|---|---|
| `--bg-app` | `#070a08` | 应用底色（叠加径向绿光与 46px 网格） |
| `--bg-rail` / `--bg-side` | 半透明 `rgba` | 图标栏、服务器列表，配合 `backdrop-filter` |
| `--bg-elevated` | `rgba(255,255,255,.035)` | 卡片、弹窗内容块 |
| `--accent` | `#3ddc73` | 启动、运行中、可操作项 |
| `--border-strong` | `rgba(74,222,128,.26)` | 选中项、焦点、绿色描边 |
| `--radius` / `--radius-lg` | `10px` / `14px` | 控件 / 卡片 |

主按钮使用 `#57ea8a → #2fc25e` 渐变 + 绿色外发光；所有绿色只出现在「可操作或正在运行」的元素上。

## 结构变化

- **标题栏**：图标改为从宣传片图标裁掉文字后的方块徽标；新增小绿点。
- **总览**：快捷操作与「已就绪」状态卡并排；服务器行显示版本标签、启动/停止文字按钮；
  下方新增「启动配置 / 服务器信息」双卡片与启动引导条。
- **控制台**：服务器摘要卡（重连/重启/停止）、PID/端口/内存/在线/TPS/运行 统计条、
  「筛选关键字 / 只看错误 / 自动贴底」筛选条、带级别标签的彩色日志、底部单行指令输入。
- **新建服务器**：6 列服务端类型卡、版本与名称双列、安装位置、Java 就绪提示、
  内存滑条与启动选项并排；下载中切换为独立进度页（大百分比、进度条、阶段点、文件行）。
- **动效**：弹窗缩放淡入、卡片/服务器行错峰上浮、进度条流光、运行状态脉冲、
  按钮悬停抬升；设置分区用 `grid-template-rows` 展开/收起，状态存入 localStorage；
  `prefers-reduced-motion` 下关闭装饰性动画；主题渐变按设置里的时长滑杆执行，0 才关闭。
- **设置页**：9 个分区卡片，标题带图标与一句说明；展开状态可折叠并跨会话记住。
- **主题**：暗色 / 亮色两种模式 + 6 套内置配色 + 任意强调色取色器；左下角图标快速切换。
  所有绿色硬编码改为 `color-mix(in srgb, var(--accent) …)`，亮色下前景叠加色由
  `--fg-rgb` 反转，分区卡片、输入框与弹窗单独覆盖浅色背景。
- **切换动画**：主题变量注册为 `@property <color>`，强调色变化由 `transition` 平滑插值；
  亮暗切换额外用一层旧主题底色淡出（`.theme-fade`）。时长设置项 `themeTransitionMs`
  默认 200 ms，设置里用 0–1000 ms 滑杆调整，0 为关闭。
- **转发徽标**：`默认` / `已转发` 使用 `tag.accent`，随强调色变化；`密钥不符` 等告警仍固定红色。

## 资源

- `src/renderer/public/logo.png`：图标版徽标（无文字，256px）。
- `src/renderer/public/block.svg`：默认服务器图标（草方块），未自定义颜色/图标的服务器使用。
- `src-tauri/icons/icon.{png,ico}` 与 `32x32.png` / `128x128.png`：同步为图标版。
- `src/renderer/src/styles/promo.css`：本次改版的全部样式覆盖，加载在 `global.css` 之后。

## 统一任务进度

- `src/renderer/src/components/TaskProgress.tsx`：新增统一进度页，百分比与圆环用
  `requestAnimationFrame` 平滑插值，进度只向前；支持阶段点、速度、文件行与操作按钮。
- 新建服务器、Modrinth / Hangar / SpigotMC / CurseForge / MC百科 / MCDReforged 安装、
  地图导出全部复用该组件。
- 服务端 `extract` / `done` 事件不带字节数，前端保留进度峰值，避免最后一刻回退。

## 物品图标

- 后端新增 `item_assets`：先扫服务端 `mods/*.jar` 的贴图与 item 模型，
  再查本机 `.minecraft` 的 asset index / objects / client jar；仍没有时只有原版物品回退 CDN。
- 打开玩家档案时一次预取背包、装备、末影箱和潜影盒里的物品，展开容器不用再等。
- 渲染层每批 8 个、最多 3 批并发；`ItemCell` 使用 `memo`。
- 未识别物品改为中性占位块，不再显示 `MO` / `LO` 这类大写缩写。
- 网络失败不写 miss，404/410 才写，60 秒后允许重试。

## 地图镜头

- 打开地图、切换维度或窗口尺寸变化时，按 `coreBounds` 居中并适应视口。
- 拖动、滚轮缩放、坐标跳转统一夹在地图范围内，不再出现大面积空白。
- 缩放档位按当前比例自适应 1 / 2 / 4 / 8 / 16 / 32 / 64 格每像素，缩放下限由主城
  范围决定，几百个 region 的世界不会缩成空白。玩家位置轮询内容不变时不再触发整张重绘。
- 瓦片、缓存和异步请求全部按 `server.id` 隔离；切换服务器时先清空画面，
  旧请求晚到也不会覆盖新服务器。
- **模组图标**：`extmeta::read_jar_icon` 从 Fabric / Quilt 的 `icon`、Forge 的
  `logoFile`、根目录 `icon.png` / `logo.png` 或 `assets/<id>/icon.png` 读取，最多 128 KB，
  以 data URL 返回；大小写不敏感，读不到时保留类型图标。
- **字体**：字体栈加入 Segoe UI Variable Text / Noto Sans SC；移除 Windows 上会让笔画变细的
  `-webkit-font-smoothing: antialiased`，并提高 `--text-muted` / `--text-faint` 对比度、
  小号标签与字段说明的字号。
- **安装目录**：以所选版本的 loader 为准（paper/bukkit → plugins，fabric/forge → mods）；
  Modrinth 的 `projectType` 对 Chunky 这类混合项目不可靠，仅作兜底。
- **server-icon.png**：新增 `server_icon` 模块，把任意尺寸 PNG 缩放成 64×64 写到
  服务器根目录；服务器属性页顶部有独立入口，弹窗可预览已有图标，代理端不显示。
- **可忽略提示**：模组页三条问题提示（前置缺失 / 前置禁用 / 仅客户端）都带忽略按钮，
  切换服务器或重新打开面板后恢复。
- **透明度**：界面不透明度范围改为 0–100%，0% 时只显示背景图。
- 地图导出改为「每像素代表 N×N 方块」（1×1 – 16×16），按像素密度与区域色差
  估算磁盘占用，流式写 PNG，不再一次性占用整张图的 RGBA 内存。
- 导出进度页新增暂停 / 继续 / 取消；控制在 region 边界生效，取消不会留下半张临时图。

## 代理端配置

- 强制主机名改为专用编辑器：每条可删除，后端候选来自当前 `[servers]`，
  支持从已添加的后端一键生成。
- `[forced-hosts]` 由后端整段重写，新增 `proxy:writeForcedHosts`；删除条目会真正删掉配置行。
- 高级选项补充中文名称与说明，页面顶部增加代理端功能概览。

## 验证

- `npm run typecheck`
- `npm test`：22 个离线测试、725 项断言通过
- `npm run tauri:build`：release exe **6.80 MB（6.48 MiB）**
- 实机截屏核对：总览、控制台、新建服务器表单、下载进度页。
