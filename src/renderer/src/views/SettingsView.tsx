import { useEffect, useRef, useState } from 'react'
import type { CSSProperties, ReactNode } from 'react'
import { Icon, type IconName } from '../components/Icon'
import type { AppSettings } from '../../../shared/types'
import { Field, MemoryRange, Switch } from '../components/ui'
import { useStore } from '../store'
import {
  DEFAULT_ACCENT,
  DEFAULT_THEME_TRANSITION,
  DEFAULT_UI,
  THEME_PRESETS,
  THEME_TRANSITION_LIMITS,
  WIDTH_LIMITS,
  clampAccent,
  clampThemeTransition,
  clampWidth
} from '../uiPrefs'

const OPEN_KEY = 'craftdesk.settings.open'

function readOpen(): Record<string, boolean> {
  try {
    const raw = localStorage.getItem(OPEN_KEY)
    if (!raw) return {}
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {}
    return parsed as Record<string, boolean>
  } catch {
    return {}
  }
}

/** 可折叠的设置分区：标题 + 图标 + 说明，状态记在 localStorage */
function SettingsSection({
  id,
  icon,
  title,
  desc,
  defaultOpen = true,
  children
}: {
  id: string
  icon: IconName
  title: string
  desc: string
  defaultOpen?: boolean
  children: ReactNode
}): JSX.Element {
  const [open, setOpen] = useState(() => {
    const stored = readOpen()[id]
    return typeof stored === 'boolean' ? stored : defaultOpen
  })
  const toggle = (): void => {
    setOpen((value) => {
      const next = !value
      try {
        localStorage.setItem(OPEN_KEY, JSON.stringify({ ...readOpen(), [id]: next }))
      } catch {
        /* 无痕模式等场景忽略 */
      }
      return next
    })
  }
  const bodyId = `settings-body-${id}`
  return (
    <section className={`settings-section ${open ? 'open' : ''}`}>
      <h3 className="settings-section-h">
        <button
          type="button"
          className="settings-section-head"
          aria-expanded={open}
          aria-controls={bodyId}
          onClick={toggle}
        >
          <span className="settings-section-icon">
            <Icon name={icon} size={16} />
          </span>
          <span className="settings-section-text">
            <b>{title}</b>
            <small>{desc}</small>
          </span>
          <Icon name="chevron-down" size={16} className="settings-section-caret" />
        </button>
      </h3>
      <div className="settings-section-body" id={bodyId}>
        <div className="settings-section-inner">{children}</div>
      </div>
    </section>
  )
}

export function SettingsView(): JSX.Element {
  const settings = useStore((s) => s.settings)
  const javaList = useStore((s) => s.javaList)
  const toast = useStore((s) => s.toast)
  const servers = useStore((s) => s.servers)
  const refresh = useStore((s) => s.refresh)
  const pythonList = useStore((s) => s.pythonList)
  const backgroundError = useStore((s) => s.backgroundError)
  const refreshPython = useStore((s) => s.refreshPython)
  const [scanning, setScanning] = useState(false)
  const [scanningPython, setScanningPython] = useState(false)
  const [installingMcdr, setInstallingMcdr] = useState(false)
  /**
   * 默认内存先在本地跟着滑条走，停顿一下再写配置。
   * 否则拖动时每个像素都发一次 IPC，界面会等着一串请求回来的旧值。
   */
  const [defaultMemory, setDefaultMemory] = useState({ min: 1024, max: 4096 })
  const memorySaveTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const pendingMemory = useRef({ min: 1024, max: 4096 })
  const patchSeq = useRef(0)
  const [transitionMs, setTransitionMs] = useState(DEFAULT_THEME_TRANSITION)
  const transitionSaveTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const pendingTransition = useRef(DEFAULT_THEME_TRANSITION)

  useEffect(() => {
    if (!settings) return
    const value = { min: settings.defaultMemoryMin, max: settings.defaultMemoryMax }
    setDefaultMemory(value)
    pendingMemory.current = value
    const ms = clampThemeTransition(settings.themeTransitionMs)
    setTransitionMs(ms)
    pendingTransition.current = ms
  }, [
    settings?.defaultMemoryMin,
    settings?.defaultMemoryMax,
    settings?.themeTransitionMs
  ])

  // 离开设置页时把还没落盘的滑条值补写一次，避免最后几百毫秒的改动丢失
  useEffect(() => {
    return () => {
      if (memorySaveTimer.current) {
        clearTimeout(memorySaveTimer.current)
        memorySaveTimer.current = null
        const value = pendingMemory.current
        void window.api.settings
          .patch({ defaultMemoryMin: value.min, defaultMemoryMax: value.max })
          .then((res) => {
            if (res.ok) useStore.setState({ settings: res.data! })
          })
      }
      if (transitionSaveTimer.current) {
        clearTimeout(transitionSaveTimer.current)
        transitionSaveTimer.current = null
        void window.api.settings
          .patch({ themeTransitionMs: pendingTransition.current })
          .then((res) => {
            if (res.ok) useStore.setState({ settings: res.data! })
          })
      }
    }
  }, [])
  const [info, setInfo] = useState<{
    version: string
    electron: string
    node: string
    chrome: string
    platform: string
    userData: string
    portable: boolean
    dataNote: string
    home: string
    cpus: number
    totalMem: number
    startedAt: number
  } | null>(null)

  useEffect(() => {
    void window.api.app
      .info()
      .then((r) => {
        if (r.ok) setInfo(r.data!)
      })
      .catch(() => undefined)
  }, [])

  useEffect(() => {
    if (!javaList.length) void scanJava()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const scanJava = async (): Promise<void> => {
    setScanning(true)
    const res = await window.api.java.detect()
    setScanning(false)
    if (res.ok) {
      toast(`找到 ${res.data!.length} 个 Java 运行环境`, 'success')
    } else {
      toast(res.error ?? '扫描失败', 'error')
    }
  }

  const scanPython = async (): Promise<void> => {
    setScanningPython(true)
    const list = await refreshPython()
    setScanningPython(false)
    if (!list.length) {
      toast('没有找到 Python，MCDReforged 需要它才能跑', 'error')
      return
    }
    const ready = list.filter((p) => p.suitable && p.mcdr).length
    toast(
      ready
        ? `找到 ${list.length} 个 Python，其中 ${ready} 个可以直接跑 MCDReforged`
        : `找到 ${list.length} 个 Python，但都还没装 mcdreforged`,
      ready ? 'success' : 'info'
    )
  }

  const pickPython = async (): Promise<void> => {
    const res = await window.api.app.pickFile('选择 python.exe')
    if (!res.ok || !res.data) return
    const list = await refreshPython(res.data)
    if (!list.length) {
      toast('这个文件不是能用的 python.exe', 'error')
      return
    }
    void patch({ pythonPath: res.data })
  }

  const installMcdrFor = async (path: string): Promise<void> => {
    setInstallingMcdr(true)
    toast('正在用 pip 安装 mcdreforged…', 'info')
    const res = await window.api.python.installMcdr(path)
    setInstallingMcdr(false)
    if (res.ok) {
      await refreshPython()
      void patch({ pythonPath: path })
      toast(`MCDReforged ${res.data?.mcdr ?? ''} 已就绪`, 'success')
    } else {
      toast(res.error ?? '安装失败', 'error')
    }
  }

  /** 选一张背景图。图片本身由主进程读成 data URL，这里只存路径 */
  const pickBackground = async (): Promise<void> => {
    const res = await window.api.app.pickFile('选择背景图片', 'image')
    if (!res.ok || !res.data) return
    // 先让主进程读一次：格式不对、文件太大都在这一步拦住，
    // 免得配置里存了一个永远显示不出来的路径
    const probe = await window.api.app.readImage(res.data)
    if (!probe.ok) {
      toast(probe.error ?? '这张图片用不了', 'error')
      return
    }
    void patch({ backgroundImage: res.data })
    toast(`背景已换成 ${res.data.split(/[\\/]/).pop()}`, 'success')
  }

  const resetAppearance = (): void => {
    void patch({
      sideWidth: DEFAULT_UI.sideWidth,
      panelWidth: DEFAULT_UI.panelWidth,
      backgroundImage: '',
      backgroundOpacity: DEFAULT_UI.backgroundOpacity,
      surfaceOpacity: DEFAULT_UI.surfaceOpacity,
      theme: 'dark',
      accentColor: DEFAULT_ACCENT,
      themeTransitionMs: DEFAULT_THEME_TRANSITION
    })
    toast('外观已恢复默认', 'success')
  }

  const patch = async (p: Partial<AppSettings>): Promise<void> => {
    const seq = ++patchSeq.current
    const res = await window.api.settings.patch(p)
    if (!res.ok) {
      toast(res.error ?? '保存失败', 'error')
      return
    }
    // 连续拖动滑条时，只让最新一次响应覆盖界面，避免旧响应把新值盖回去
    if (seq === patchSeq.current) useStore.setState({ settings: res.data! })
  }

  const changeTransition = (value: number): void => {
    setTransitionMs(value)
    pendingTransition.current = value
    if (transitionSaveTimer.current) clearTimeout(transitionSaveTimer.current)
    transitionSaveTimer.current = setTimeout(() => {
      transitionSaveTimer.current = null
      void patch({ themeTransitionMs: value })
    }, 250)
  }

  const changeDefaultMemory = (value: { min: number; max: number }): void => {
    setDefaultMemory(value)
    pendingMemory.current = value
    if (memorySaveTimer.current) clearTimeout(memorySaveTimer.current)
    memorySaveTimer.current = setTimeout(() => {
      memorySaveTimer.current = null
      void patch({ defaultMemoryMin: value.min, defaultMemoryMax: value.max })
    }, 350)
  }

  if (!settings) return <div className="center-state">正在读取设置…</div>

  const pickJava = async (): Promise<void> => {
    const res = await window.api.app.pickFile('选择 java.exe')
    if (!res.ok || !res.data) return
    const probe = await window.api.java.probe(res.data)
    if (probe.ok) {
      useStore.setState((s) => ({
        javaList: [probe.data!, ...s.javaList.filter((j) => j.path !== probe.data!.path)]
      }))
    }
    void patch({ javaPath: res.data })
  }

  return (
    <div className="dash settings-page">
      <div className="form">
        {/*
          个性化放在最前面：改完立刻能看见效果，不用往下翻。
          所有改动都是即时生效的（patch 之后整棵树的 CSS 变量就变了），
          这里的控件只负责写值。
        */}
        <SettingsSection id="appearance" icon="image" title="外观与个性化" desc="主题、强调色、窗口宽度与背景" defaultOpen>

          <Field label="主题模式" hint="暗色 / 亮色">
            <div className="seg-row">
              {(['dark', 'light'] as const).map((mode) => (
                <button
                  key={mode}
                  className={`chip-btn ${settings.theme === mode ? 'active' : ''}`}
                  onClick={() => void patch({ theme: mode })}
                >
                  <Icon name={mode === 'dark' ? 'moon' : 'sun'} size={14} />
                  {mode === 'dark' ? '暗色' : '亮色'}
                </button>
              ))}
            </div>
          </Field>

          <Field label="内置主题" hint="同时切换模式与强调色">
            <div className="theme-presets">
              {THEME_PRESETS.map((preset) => {
                const active =
                  settings.theme === preset.mode &&
                  clampAccent(settings.accentColor) === preset.accent
                return (
                  <button
                    key={preset.id}
                    className={`theme-preset ${active ? 'active' : ''}`}
                    onClick={() =>
                      void patch({ theme: preset.mode, accentColor: preset.accent })
                    }
                  >
                    <span className="theme-preset-dot" style={{ background: preset.accent }} />
                    <span>{preset.name}</span>
                    <Icon name={preset.mode === 'dark' ? 'moon' : 'sun'} size={12} />
                  </button>
                )
              })}
            </div>
          </Field>

          <Field label="强调色" hint="高亮、按钮和选中态">
            <input
              className="accent-color"
              type="color"
              value={clampAccent(settings.accentColor)}
              aria-label="自定义强调色"
              onChange={(e) => void patch({ accentColor: e.target.value })}
            />
            <span className="hint mono-hint">{clampAccent(settings.accentColor)}</span>
          </Field>

          <Field
            label="主题切换动画"
            hint={`${THEME_TRANSITION_LIMITS.min} ~ ${THEME_TRANSITION_LIMITS.max} ms`}
          >
            <input
              className="range"
              type="range"
              min={THEME_TRANSITION_LIMITS.min}
              max={THEME_TRANSITION_LIMITS.max}
              step={100}
              value={transitionMs}
              onChange={(e) =>
                changeTransition(clampThemeTransition(Number(e.target.value)))
              }
            />
            <span className="hint num-hint">
              {transitionMs === 0 ? '关闭' : `${(transitionMs / 1000).toFixed(1)} s`}
            </span>
          </Field>

          <Field label="左侧列表宽度" hint={`${WIDTH_LIMITS.side.min} ~ ${WIDTH_LIMITS.side.max} px`}>
            <input
              className="range"
              type="range"
              min={WIDTH_LIMITS.side.min}
              max={WIDTH_LIMITS.side.max}
              step={2}
              value={clampWidth('side', settings.sideWidth)}
              onChange={(e) => void patch({ sideWidth: clampWidth('side', Number(e.target.value)) })}
            />
            <input
              className="input narrow"
              type="number"
              min={WIDTH_LIMITS.side.min}
              max={WIDTH_LIMITS.side.max}
              value={clampWidth('side', settings.sideWidth)}
              onChange={(e) => void patch({ sideWidth: clampWidth('side', Number(e.target.value)) })}
            />
            <span className="hint">px</span>
          </Field>

          <Field
            label="右侧面板宽度"
            hint={`${WIDTH_LIMITS.panel.min} ~ ${WIDTH_LIMITS.panel.max} px`}
          >
            <input
              className="range"
              type="range"
              min={WIDTH_LIMITS.panel.min}
              max={WIDTH_LIMITS.panel.max}
              step={2}
              value={clampWidth('panel', settings.panelWidth)}
              onChange={(e) => void patch({ panelWidth: clampWidth('panel', Number(e.target.value)) })}
            />
            <input
              className="input narrow"
              type="number"
              min={WIDTH_LIMITS.panel.min}
              max={WIDTH_LIMITS.panel.max}
              value={clampWidth('panel', settings.panelWidth)}
              onChange={(e) => void patch({ panelWidth: clampWidth('panel', Number(e.target.value)) })}
            />
            <span className="hint">px</span>
          </Field>

          <Field label="背景图片" hint="铺满窗口">
            <button className="btn sm" onClick={() => void pickBackground()}>
              <Icon name="image" size={14} />
              选择图片
            </button>
            {settings.backgroundImage && (
              <>
                <span className="hint ellipsis" title={settings.backgroundImage}>
                  {settings.backgroundImage.split(/[\\/]/).pop()}
                </span>
                <button
                  className="btn sm ghost"
                  onClick={() => void patch({ backgroundImage: '' })}
                >
                  清除
                </button>
              </>
            )}
          </Field>

          <Field label="背景不透明度" hint="图的可见程度">
            <input
              className="range"
              type="range"
              min={0}
              max={100}
              step={1}
              disabled={!settings.backgroundImage}
              value={Math.round(settings.backgroundOpacity * 100)}
              onChange={(e) =>
                void patch({ backgroundOpacity: Number(e.target.value) / 100 })
              }
            />
            <span className="hint num-hint">{Math.round(settings.backgroundOpacity * 100)}%</span>
          </Field>

          <Field label="界面不透明度" hint="0% 时只剩背景图">
            <input
              className="range"
              type="range"
              min={0}
              max={100}
              step={1}
              value={Math.round(settings.surfaceOpacity * 100)}
              onChange={(e) => void patch({ surfaceOpacity: Number(e.target.value) / 100 })}
            />
            <span className="hint num-hint">{Math.round(settings.surfaceOpacity * 100)}%</span>
          </Field>

          {backgroundError && settings.backgroundImage && (
            <div className="hint form-note" style={{ color: 'var(--warn)', marginBottom: 4 }}>
              这张背景图现在读不出来，已经按「没有背景」显示：{backgroundError}
            </div>
          )}

          <div className="hint form-note" style={{ marginBottom: 10 }}>
            两侧宽度也可以直接把鼠标移到分界线上拖动，双击分界线恢复默认。
            <br />
            背景图支持 png / jpg / webp / gif / bmp，32 MB 以内，会按窗口比例铺满（居中裁切）。
            {settings.backgroundImage ? '' : ' 没选背景图时，「界面不透明度」不会有变化。'}
          </div>

          <Field label="恢复默认">
            <button className="btn sm" onClick={resetAppearance}>
              <Icon name="refresh" size={14} />
              恢复默认外观
            </button>
          </Field>
        </SettingsSection>

        <SettingsSection id="java" icon="cpu" title="Java 运行环境" desc="默认 JDK 与已检测到的版本">
          <Field label="默认 Java" hint="新建服务器时默认使用这个">
            <select
              className="select"
              value={settings.javaPath}
              onChange={(e) => void patch({ javaPath: e.target.value })}
            >
              <option value="">未设置</option>
              {javaList.map((j) => (
                <option key={j.path} value={j.path}>
                  Java {j.major || '?'} · {j.version} · {j.vendor}
                </option>
              ))}
            </select>
            <button className="btn sm" onClick={() => void pickJava()}>
              浏览
            </button>
            <button className="btn sm" disabled={scanning} onClick={() => void scanJava()}>
              <Icon name="refresh" size={14} />
              {scanning ? '扫描中…' : '重新扫描'}
            </button>
          </Field>

          {javaList.length > 0 && (
            <div style={{ marginTop: 8 }}>
              {javaList.map((j) => (
                <div key={j.path} className="row">
                  <span className={`settings-env-badge ${j.major >= 17 ? 'ok' : 'warn'}`}>
                    <Icon name="cpu" size={13} />
                    <b>{j.major || '?'}</b>
                  </span>
                  <div className="row-main">
                    <div className="row-title">
                      Java {j.major} · {j.version}
                      {j.major >= 21 && <span className="tag green">支持 1.21</span>}
                    </div>
                    <div className="row-sub" title={j.path}>
                      {j.path}
                    </div>
                  </div>
                </div>
              ))}
            </div>
          )}

          {!javaList.length && !scanning && (
            <div className="hint" style={{ marginTop: 8 }}>
              没有找到 Java。请安装 JDK / JRE，或者手动指定 java.exe 的路径。
            </div>
          )}
        </SettingsSection>

        {/*
          MCDReforged 是 Python 程序，不是 jar：能不能用取决于
          有没有 Python、够不够新、里面装了 mcdreforged 没。三件事分开说。
        */}
        <SettingsSection id="python" icon="package" title="Python / MCDReforged" desc="MCDR 托管的运行时">
          <Field label="默认 Python" hint="用 MCDReforged 托管服务器时默认使用这个">
            <select
              className="select"
              value={settings.pythonPath}
              onChange={(e) => void patch({ pythonPath: e.target.value })}
            >
              <option value="">未设置</option>
              {pythonList.map((p) => (
                <option key={p.path} value={p.path}>
                  Python {p.version}
                  {p.mcdr ? ` · MCDR ${p.mcdr}` : ''}
                </option>
              ))}
            </select>
            <button className="btn sm" onClick={() => void pickPython()}>
              浏览
            </button>
            <button className="btn sm" disabled={scanningPython} onClick={() => void scanPython()}>
              <Icon name="refresh" size={14} />
              {scanningPython ? '检测中…' : '重新检测'}
            </button>
          </Field>

          {pythonList.length > 0 && (
            <div style={{ marginTop: 8 }}>
              {pythonList.map((p) => {
                const canRun = p.suitable && Boolean(p.mcdr)
                return (
                  <div key={p.path} className="row">
                    <span
                      className={`settings-env-badge ${canRun ? 'ok' : p.suitable ? 'warn' : 'muted'}`}
                    >
                      <Icon name="package" size={13} />
                      <b>
                        {p.major}.{p.minor}
                      </b>
                    </span>
                    <div className="row-main">
                      <div className="row-title">
                        Python {p.version}
                        {p.mcdr ? (
                          <span className="tag green">MCDReforged {p.mcdr}</span>
                        ) : p.suitable ? (
                          <span className="tag orange">未装 mcdreforged</span>
                        ) : (
                          <span className="tag">版本过低</span>
                        )}
                      </div>
                      <div className="row-sub" title={p.path}>
                        {p.path}
                      </div>
                    </div>
                    <div className="row-actions">
                      <button
                        className="btn sm ghost"
                        disabled={!p.suitable || installingMcdr}
                        title={
                          p.suitable
                            ? 'pip install --upgrade mcdreforged'
                            : 'MCDReforged 需要 Python 3.8 及以上'
                        }
                        onClick={() => void installMcdrFor(p.path)}
                      >
                        <Icon name="download" size={14} />
                        {p.mcdr ? '更新 MCDR' : '安装 MCDR'}
                      </button>
                    </div>
                  </div>
                )
              })}
            </div>
          )}

          {!pythonList.length && !scanningPython && (
            <div className="hint" style={{ marginTop: 8 }}>
              没有找到 Python。MCDReforged 是个 Python 程序，要装它得先有
              <code> python.exe</code>：去 python.org 装 3.8 以上的版本（勾上 Add to PATH），
              或者用 Microsoft Store 装，然后点「重新检测」。
              <br />
              只用原版 / Paper / Forge 这些服务端的话，不需要 Python。
            </div>
          )}
        </SettingsSection>

        <SettingsSection id="defaults" icon="server" title="新建服务器默认值" desc="内存与 JVM 参数的初始值">
          <Field label="默认内存分配" hint="新建服务器时的起始值">
            <MemoryRange
              min={defaultMemory.min}
              max={defaultMemory.max}
              onChange={changeDefaultMemory}
            />
          </Field>
          <Field label="默认 JVM 参数">
            <textarea
              className="textarea"
              value={settings.defaultJvmArgs}
              onChange={(e) => void patch({ defaultJvmArgs: e.target.value })}
            />
          </Field>
        </SettingsSection>

        <SettingsSection id="sources" icon="download" title="下载源" desc="CurseForge 等站点的凭据">
          <Field label="CurseForge API Key" hint="留空则 CurseForge 源不可用">
            <input
              className="input"
              type="password"
              value={settings.curseforgeApiKey}
              placeholder="粘贴 CurseForge 的 API Key"
              spellCheck={false}
              onChange={(e) => void patch({ curseforgeApiKey: e.target.value })}
            />
            <button
              className="btn sm"
              onClick={() =>
                void window.api.app.openExternal('https://console.curseforge.com/?#/api-keys')
              }
            >
              <Icon name="external" size={14} />
              去申请
            </button>
          </Field>
          <div className="hint form-note">
            CurseForge 官方 API 不接受匿名请求，必须带 Key。免费申请，填进来即可在「下载扩展」里搜索。
            <br />
            Modrinth 和 Hangar 不需要 Key，SpigotMC 用第三方 Spiget 接口。
          </div>
        </SettingsSection>

        <SettingsSection id="behavior" icon="sliders" title="行为" desc="退出策略与日志保留">
          <Field label="退出时自动停止所有服务器" hint="避免留下后台 Java 进程">
            <Switch
              checked={settings.stopOnExit}
              onChange={(v) => void patch({ stopOnExit: v })}
            />
          </Field>
          <Field label="日志保留行数" hint="主进程内存中保留的日志上限">
            <input
              className="input"
              type="number"
              min={500}
              max={50000}
              step={500}
              value={settings.maxLogLines}
              onChange={(e) =>
                void patch({
                  maxLogLines: Math.min(50000, Math.max(500, Math.round(Number(e.target.value) || 500)))
                })
              }
            />
          </Field>
        </SettingsSection>

        <SettingsSection id="data" icon="folder" title="数据与维护" desc="配置文件位置与刷新">
          <Field label="服务器总数">
            <span className="hint">{servers.length} 个</span>
          </Field>
          <Field label="配置文件">
            <button className="btn sm" onClick={() => void window.api.app.revealUserData()}>
              <Icon name="folder-open" size={14} />
              打开配置目录
            </button>
          </Field>
          <Field label="刷新列表">
            <button
              className="btn sm"
              onClick={() => {
                void refresh()
                void useStore.getState().init()
                toast('已重新载入', 'success')
              }}
            >
              <Icon name="refresh" size={14} />
              重新载入
            </button>
          </Field>
        </SettingsSection>

        <SettingsSection id="memory" icon="activity" title="内存参考" desc="按服务端类型估算内存">
          <div className="hint" style={{ lineHeight: 2 }}>
            原版服务端 2~4 GB 通常够用；装了 50 个插件建议 6 GB 以上；
            <br />
            模组服按模组数量给，一般每个大型模组预留 100~200 MB。
            <br />
            建议最大内存不要超过物理内存的 70%，把余量留给系统和存档缓存。
          </div>
        </SettingsSection>
        <SettingsSection id="runtime" icon="monitor" title="运行环境" desc="版本、平台与配置位置">
          {info && (
            <div className="card" style={{ padding: '12px 14px' }}>
              <EnvRow k="CraftDesk 版本" v={info.version} />
              <EnvRow k="应用运行时" v={`${info.electron} / ${info.chrome}`} />
              <EnvRow k="主进程" v={info.node} />
              <EnvRow k="平台" v={info.platform} />
              <EnvRow
                k="本次启动"
                v={new Date(info.startedAt).toLocaleString('zh-CN', { hour12: false })}
              />
              <EnvRow
                k="配置存放位置"
                v={
                  <>
                    {info.portable && <span className="tag green">便携模式</span>}
                    <span style={{ fontFamily: 'var(--mono)', wordBreak: 'break-all' }}>
                      {info.userData}
                    </span>
                    <div className="hint" style={{ marginTop: 2 }}>{info.dataNote}</div>
                  </>
                }
                mono
              />
            </div>
          )}
          <div className="hint" style={{ marginTop: 8 }}>
            「本次启动」早于你最后一次改动的话，说明跑的还是旧实例——
            关掉窗口重开即可。
          </div>
        </SettingsSection>
      </div>
    </div>
  )
}

function EnvRow({ k, v, mono }: { k: string; v: ReactNode; mono?: boolean }): JSX.Element {
  const row: CSSProperties = {
    display: 'flex',
    gap: 16,
    padding: '5px 0',
    fontSize: 12.5,
    borderBottom: '1px solid var(--border-soft)'
  }
  return (
    <div style={row}>
      <span style={{ color: 'var(--text-muted)', width: 170, flexShrink: 0 }}>{k}</span>
      <span
        style={{
          color: 'var(--text-dim)',
          fontFamily: mono ? 'var(--mono)' : undefined,
          wordBreak: 'break-all',
          flex: 1
        }}
      >
        {v}
      </span>
    </div>
  )
}
