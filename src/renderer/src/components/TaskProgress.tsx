import { useEffect, useRef, useState, type ReactNode } from 'react'
import { Icon, type IconName } from './Icon'
import { formatBytes } from '../utils'

/**
 * 把目标进度压成连续值。
 *
 * 下载事件的频率不固定：有时一秒几十个 chunk，有时卡住几百毫秒。
 * 直接把 percent 塞进 style 会出现「一格一格跳」的观感，这里用
 * requestAnimationFrame 追目标值，快的时候不拖、慢的时候不跳。
 */
function useSmoothNumber(target: number, active = true): number {
  const [shown, setShown] = useState(target)
  const targetRef = useRef(target)
  const shownRef = useRef(target)
  targetRef.current = target

  useEffect(() => {
    if (!active) {
      shownRef.current = targetRef.current
      setShown(targetRef.current)
      return
    }
    let raf = 0
    const tick = (): void => {
      const diff = targetRef.current - shownRef.current
      if (Math.abs(diff) < 0.08) {
        shownRef.current = targetRef.current
        setShown(targetRef.current)
        return
      }
      shownRef.current += diff * 0.18
      setShown(shownRef.current)
      raf = requestAnimationFrame(tick)
    }
    raf = requestAnimationFrame(tick)
    return () => cancelAnimationFrame(raf)
  }, [target, active])

  return shown
}

/** 两次 received 采样的差值估算速度，事件稀疏时保持上一次的值 */
function useTransferSpeed(received: number | undefined, percent: number): number {
  const [speed, setSpeed] = useState(0)
  const prev = useRef<{ at: number; received: number } | null>(null)

  useEffect(() => {
    if (received == null || received === 0 || percent >= 100) {
      setSpeed(0)
      prev.current = null
      return
    }
    const now = Date.now()
    const last = prev.current
    if (last && received >= last.received) {
      const dt = (now - last.at) / 1000
      if (dt >= 0.35) {
        setSpeed((received - last.received) / dt)
        prev.current = { at: now, received }
      }
    } else {
      prev.current = { at: now, received }
    }
  }, [received, percent])

  return speed
}

function taskStep(percent: number, steps: string[]): number {
  if (!steps.length) return 0
  if (percent >= 100) return steps.length - 1
  if (percent <= 0) return 0
  return Math.min(steps.length - 2, 1 + Math.floor((percent / 100) * (steps.length - 2)))
}

export interface TaskFile {
  name: ReactNode
  detail?: ReactNode
  tag?: string
}

export interface TaskProgressProps {
  title: ReactNode
  subtitle?: ReactNode
  percent: number
  icon?: IconName
  steps?: string[]
  step?: number
  received?: number
  metaLeft?: ReactNode
  metaRight?: ReactNode
  file?: TaskFile
  note?: ReactNode
  action?: ReactNode
  compact?: boolean
  className?: string
}

/**
 * 下载 / 导出的统一进度页。
 *
 * 新建服务端、模组插件下载、地图导出都用同一套视觉，避免每个入口各写一份
 * 百分比和进度条。百分比和圆环走平滑插值，进度条本身不再做 CSS 过渡，
 * 避免「缓动叠缓动」造成拖影。
 */
export function TaskProgress({
  title,
  subtitle,
  percent,
  icon = 'download',
  steps,
  step,
  received,
  metaLeft,
  metaRight,
  file,
  note,
  action,
  compact = false,
  className = ''
}: TaskProgressProps): JSX.Element {
  const raw = Math.max(0, Math.min(100, Number.isFinite(percent) ? percent : 0))
  // 进度只向前：后端的 extract/done 事件带 0 字节，百分比会被算回 0，
  // 这里保留峰值，避免进度条在最后一刻倒退。
  const peak = useRef(0)
  peak.current = Math.max(peak.current, raw)
  const shown = useSmoothNumber(peak.current)
  const speed = useTransferSpeed(received, raw)
  const activeStep = step ?? (steps ? taskStep(raw, steps) : 0)

  return (
    <div className={`install-view task-progress ${compact ? 'compact' : ''} ${className}`.trim()}>
      <div className="install-orb">
        <span
          className="task-ring"
          style={{
            background: `conic-gradient(from -90deg, var(--accent) ${shown * 3.6}deg, rgba(255,255,255,.075) 0)`
          }}
        />
        <Icon name={icon} size={compact ? 24 : 32} strokeWidth={1.7} />
      </div>

      <div className="install-title">{title}</div>
      {subtitle && <div className="install-sub">{subtitle}</div>}

      <div className="install-pct">
        {Math.round(shown)}
        <small>%</small>
      </div>

      <div className="install-bar-row">
        <div className="install-bar">
          <div style={{ width: `${shown}%` }} />
        </div>
        {speed > 0 && <span className="install-speed">{formatBytes(speed)}/s</span>}
      </div>

      {(metaLeft || metaRight) && (
        <div className="install-meta">
          <span>{metaLeft}</span>
          <span>{metaRight}</span>
        </div>
      )}

      {steps && steps.length > 0 && (
        <div className="install-steps">
          {steps.map((label, i) => (
            <span
              key={label}
              className={`install-step ${i === activeStep ? 'active' : i < activeStep ? 'done' : ''}`}
            >
              <span className="install-step-dot" />
              {label}
            </span>
          ))}
        </div>
      )}

      {file && (
        <div className="install-file">
          <span className="install-file-icon">
            <Icon name="file" size={15} />
          </span>
          <div className="install-file-main">
            <b>{file.name}</b>
            {file.detail && <span>{file.detail}</span>}
          </div>
          {file.tag && <span className="install-tag">{file.tag}</span>}
        </div>
      )}

      {(note || action) && (
        <div className="task-progress-foot">
          <span className="create-foot-note">{note}</span>
          <div className="spacer" />
          {action}
        </div>
      )}
    </div>
  )
}
