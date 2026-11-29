import { useMemo } from 'react'
import { useStore } from './store'
import type { DownloadProgress } from '../../shared/types'

/**
 * 当前正在下载的任务。
 *
 * 后端在 registry:install / create / network:join 里都会发 `download:progress`，
 * App 把它们写进 downloads store。任务完成时 store 会删除对应 key，
 * 所以这里只取「正在进行」的任务；调用方在 installing 期间展示。
 */
export function useDownloadTask(active: boolean, prefix = ''): DownloadProgress | null {
  const downloads = useStore((s) => s.downloads)
  return useMemo(() => {
    if (!active) return null
    const list = Object.values(downloads).filter((d) => !prefix || d.taskId.startsWith(prefix))
    if (!list.length) return null
    // taskId 末尾是毫秒时间戳；解析成数字再比，避免前缀变化影响顺序
    const stamp = (id: string): number => {
      const match = id.match(/(\d+)$/)
      return match ? Number(match[1]) : 0
    }
    return list.sort((a, b) => stamp(b.taskId) - stamp(a.taskId))[0]
  }, [active, downloads, prefix])
}
