import { useCallback, useEffect, useState } from 'react'
import { Icon } from './Icon'
import { Modal } from './ui'
import { useStore } from '../store'
import type { ServerView } from '../../../shared/types'

/**
 * Minecraft 客户端服务器列表里的图标。
 *
 * 官方文件是服务器根目录的 `server-icon.png`（PNG、64×64、与
 * server.properties 同级）。用户手里的素材通常叫 icon.png，尺寸也不固定；
 * 后端统一缩放后再写入，这里只负责预览和触发。
 */
export function ServerListIconDialog({
  server,
  onClose
}: {
  server: ServerView
  onClose: () => void
}): JSX.Element {
  const toast = useStore((s) => s.toast)
  const [icon, setIcon] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const load = useCallback(async (): Promise<void> => {
    const res = await window.api.servers.minecraftIcon(server.id)
    if (res.ok) setIcon(res.data?.dataUrl ?? null)
  }, [server.id])

  useEffect(() => {
    void load()
  }, [load])

  const pick = async (): Promise<void> => {
    const picked = await window.api.app.pickFile('选择服务器列表图标（PNG）', 'png')
    if (!picked.ok || !picked.data) return
    setBusy(true)
    const res = await window.api.servers.setMinecraftIcon(server.id, picked.data)
    setBusy(false)
    if (!res.ok) {
      toast(res.error ?? '这张图片用不了', 'error')
      return
    }
    await load()
    toast('已写入 server-icon.png，重启服务器后客户端可见', 'success')
  }

  return (
    <Modal
      title="Minecraft 服务器图标"
      onClose={onClose}
      size="slim"
      footer={
        <>
          <div className="spacer" />
          <button className="btn" onClick={onClose}>
            关闭
          </button>
          <button className="btn primary" disabled={busy} onClick={() => void pick()}>
            <Icon name="image" size={14} />
            {busy ? '处理中…' : icon ? '更换图片…' : '选择图片…'}
          </button>
        </>
      }
    >
      <div className="mc-icon-panel">
        {icon ? (
          <img className="mc-icon-large" src={icon} alt="server-icon.png" />
        ) : (
          <span className="mc-icon-large empty">无图标</span>
        )}
        <div>
          <div className="icon-preview-name">{server.name}</div>
          <div className="hint">
            会写成服务器根目录（<code>server.properties</code> 旁边）的
            <code> server-icon.png</code>：PNG、64×64。任意尺寸的 PNG 都可以，
            CraftDesk 会自动缩放；重启服务器后客户端的多人游戏列表即可看到。
          </div>
        </div>
      </div>
    </Modal>
  )
}
