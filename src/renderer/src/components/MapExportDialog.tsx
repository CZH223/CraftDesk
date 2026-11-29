import { useEffect, useState } from 'react'
import { Icon } from './Icon'
import { TaskProgress } from './TaskProgress'
import { Modal } from './ui'
import { useStore } from '../store'
import { formatBytes as fmtBytes } from '../utils'
import type {
  MapExportEstimate,
  MapExportProgress,
  MapExportResult
} from '../../../shared/types'

const STEPS = [1, 2, 4, 8, 16]
const DEFAULT_STEP = 4

/**
 * 地图导出。
 *
 * 全部导出：当前维度的所有 region 拼成一张 PNG。
 * 分块导出：8 邻接连通块各一张；只要 region 挨着就画在一起，完全独立的才拆开。
 * 虚空 / 没有地表的格子保持透明。
 */
export function MapExportDialog({
  serverId,
  dim,
  dimLabel,
  onClose
}: {
  serverId: string
  dim: string
  dimLabel: string
  onClose: () => void
}): JSX.Element {
  const toast = useStore((s) => s.toast)
  const [busy, setBusy] = useState<'all' | 'components' | null>(null)
  const [paused, setPaused] = useState(false)
  const [canceling, setCanceling] = useState(false)
  const [progress, setProgress] = useState<MapExportProgress | null>(null)
  const [result, setResult] = useState<MapExportResult | null>(null)
  const [step, setStep] = useState(DEFAULT_STEP)
  const [estimateAll, setEstimateAll] = useState<MapExportEstimate | null>(null)
  const [estimateParts, setEstimateParts] = useState<MapExportEstimate | null>(null)

  useEffect(() => {
    return window.api.map.onExportProgress((p) => {
      if (p.serverId === serverId && p.dim === dim) setProgress(p)
    })
  }, [serverId, dim])

  // 弹窗被卸载时不要让后端继续空跑
  useEffect(() => {
    return () => {
      void window.api.map.exportControl('cancel')
    }
  }, [])

  // 改步长后稍等一下再预估
  useEffect(() => {
    let alive = true
    // 步长 / 维度变了先隐藏旧尺寸，避免显示上一档的估算
    setEstimateAll(null)
    setEstimateParts(null)
    const timer = setTimeout(() => {
      void Promise.all([
        window.api.map.exportEstimate(serverId, dim, 'all', step),
        window.api.map.exportEstimate(serverId, dim, 'components', step)
      ]).then(([all, parts]) => {
        if (!alive) return
        setEstimateAll(all.ok ? all.data! : null)
        setEstimateParts(parts.ok ? parts.data! : null)
      })
    }, 220)
    return () => {
      alive = false
      clearTimeout(timer)
    }
  }, [serverId, dim, step])

  const run = async (mode: 'all' | 'components'): Promise<void> => {
    setBusy(mode)
    setPaused(false)
    setCanceling(false)
    setProgress(null)
    setResult(null)
    const res = await window.api.map.exportMap(serverId, dim, mode, step)
    setBusy(null)
    setPaused(false)
    setCanceling(false)
    if (!res.ok) {
      toast(res.error ?? '导出地图失败', 'error')
      return
    }
    if (res.data!.canceled) {
      toast('已取消导出', 'info')
      // 已经写完的图仍然有效，保留结果列表
      if (res.data!.files.length) setResult(res.data!)
      return
    }
    setResult(res.data!)
  }

  const control = async (action: 'pause' | 'resume' | 'cancel'): Promise<void> => {
    if (action === 'cancel') setCanceling(true)
    const res = await window.api.map.exportControl(action)
    if (!res.ok) {
      if (action === 'cancel') setCanceling(false)
      toast(res.error ?? '导出控制失败', 'error')
      return
    }
    if (action !== 'cancel') setPaused(action === 'pause')
  }

  const percent =
    progress && progress.total > 0
      ? Math.min(100, Math.round((progress.done / progress.total) * 100))
      : 0

  const openDir = (): void => {
    if (!result?.dir) return
    void window.api.fs.open(result.dir, '').then((res) => {
      if (!res.ok) toast(res.error ?? '打开目录失败', 'error')
    })
  }

  const warnings = [...new Set([estimateAll?.warning, estimateParts?.warning].filter(Boolean))]
  const warning = warnings.length ? warnings.join(' ') : null

  return (
    <Modal
      title={busy ? '正在导出地图' : '导出地图'}
      onClose={onClose}
      footer={
        <>
          <button
            className="btn"
            onClick={() => (busy ? void control('cancel') : onClose())}
            disabled={Boolean(busy) && canceling}
          >
            {busy ? (canceling ? '正在取消…' : '取消导出') : '关闭'}
          </button>
          <div className="spacer" />
          {result && (
            <button className="btn" onClick={openDir}>
              打开文件夹
            </button>
          )}
          <button
            className="btn"
            disabled={Boolean(busy)}
            onClick={() => void run('components')}
          >
            分块导出
          </button>
          <button
            className="btn primary"
            disabled={Boolean(busy)}
            onClick={() => void run('all')}
          >
            <Icon name="download" size={14} />
            {busy ? `正在导出 ${percent}%` : '全部导出'}
          </button>
        </>
      }
    >
      {busy ? (
        <TaskProgress
          icon="map"
          percent={percent}
          title={
            <>
              正在导出 <em>{dimLabel}</em>
            </>
          }
          subtitle={
            canceling
              ? '正在取消，当前区域写完后停止…'
              : paused
                ? '已暂停 · 点击「继续」恢复导出'
                : busy === 'all'
                  ? '全部导出 · 拼成一张 PNG'
                  : '分块导出 · 独立区域分块'
          }
          steps={['准备区域', '渲染区块', '写入 PNG', '完成']}
          step={percent >= 100 ? 3 : percent > 0 ? (percent < 70 ? 1 : 2) : 0}
          metaLeft={progress?.label || '准备中…'}
          metaRight={progress ? `${progress.done} / ${progress.total}` : ''}
          file={{
            name: `${dimLabel}-${busy === 'all' ? '全部' : '分块'}.png`,
            detail: '透明背景 · 流式拼接，不占用整张图的 RGBA 内存',
            tag: paused ? '已暂停' : '导出中'
          }}
          note="导出期间可以继续看地图；暂停和取消会在当前区域写完后生效。"
          action={
            <div style={{ display: 'flex', gap: 8 }}>
              <button
                className="btn"
                disabled={canceling}
                onClick={() => void control(paused ? 'resume' : 'pause')}
              >
                <Icon name={paused ? 'play' : 'pause'} size={14} />
                {paused ? '继续' : '暂停'}
              </button>
              <button
                className="btn"
                disabled={canceling}
                onClick={() => void control('cancel')}
              >
                <Icon name="x" size={14} />
                取消
              </button>
            </div>
          }
        />
      ) : (
        <>
      <div className="map-export-size">
        <div className="map-export-size-head">
          <span>每像素代表</span>
          <div className="map-export-presets" style={{ margin: 0 }}>
            {STEPS.map((v) => (
              <button
                key={v}
                className={`chip-btn ${step === v ? 'active' : ''}`}
                disabled={Boolean(busy)}
                onClick={() => setStep(v)}
              >
                {v}×{v}
              </button>
            ))}
          </div>
        </div>
        <div className="hint">
          1 个像素对应 {step}×{step} 个方块；数值越大图片越小、导出越快。
          下面是根据当前维度算出的实际尺寸和更精确的磁盘占用估算。
        </div>
      </div>

      <div className="map-export-estimate">
        {estimateAll && (
          <div>
            <b>全部导出</b>：{estimateAll.width}×{estimateAll.height} · 预计{' '}
            {fmtBytes(estimateAll.estimatedBytesLow)}–{fmtBytes(estimateAll.estimatedBytesHigh)}
          </div>
        )}
        {estimateParts && (
          <div>
            <b>分块导出</b>：{estimateParts.targets.length} 张，最大{' '}
            {estimateParts.width}×{estimateParts.height} · 预计{' '}
            {fmtBytes(estimateParts.estimatedBytesLow)}–
            {fmtBytes(estimateParts.estimatedBytesHigh)}
          </div>
        )}
        {warning && <div className="map-export-warning">⚠ {warning}</div>}
      </div>

      <div className="map-export-intro">
        <div>
          <b>全部导出</b>：把当前维度（{dimLabel}）的所有区域拼成一张 PNG。
        </div>
        <div>
          <b>分块导出</b>：把完全独立的区域分别输出；只要区域之间挨着（边或角），
          就算同一块，一起输出。
        </div>
        <div className="hint" style={{ marginTop: 6 }}>
          虚空和没有地表数据的格子会保持透明。导出采用流式拼接，不会一次性
          占用整张图的 RGBA 内存；步长 1×1 且区域很多时文件会较大。
        </div>
      </div>

      {result && (
        <div className="map-export-result">
          <div className="detect-name">
            已导出 {result.files.length} 张图
            {result.failures > 0 ? `，${result.failures} 个区域读取失败` : ''}
          </div>
          {result.files.map((f) => (
            <div key={f.path} className="map-export-file">
              <Icon name="map" size={14} />
              <span className="map-export-path" title={f.path}>
                {f.path}
              </span>
              <span className="map-export-meta">
                {f.width}×{f.height} · {f.regions} 区域
              </span>
            </div>
          ))}
          <div className="hint" style={{ marginTop: 8 }}>
            共 {result.components} 个连通块，用时 {(result.ms / 1000).toFixed(1)} 秒。
          </div>
        </div>
      )}
        </>
      )}
    </Modal>
  )
}
