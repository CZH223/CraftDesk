/**
 * Tauri IPC 适配层。
 *
 * Electron 版通过 preload 的 contextBridge 暴露 `window.api`；Tauri 版在
 * renderer 启动时安装同形对象。所有通道统一走 Rust 的 `api_invoke`，
 * 错误统一包成 `{ ok:false, error }`，界面不会崩。
 */
import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import type { CraftDeskApi } from '../../preload/index'

interface IpcResult<T = unknown> {
  ok: boolean
  data?: T
  error?: string
}

const SOURCE_LIST = [
  { key: 'modrinth', label: 'Modrinth', hint: '模组与插件，API 最完整' },
  { key: 'hangar', label: 'Hangar', hint: 'Paper 官方插件站' },
  { key: 'spigot', label: 'SpigotMC', hint: '老牌插件站，Spigot 自托管的资源无法自动下载' },
  { key: 'curseforge', label: 'CurseForge', hint: '模组为主，需要自备 API Key' },
  { key: 'mcdr', label: 'MCDR 插件', hint: 'MCDReforged 的 Python 插件' }
] as const

function call(channel: string, ...args: unknown[]): Promise<any> {
  return invoke<IpcResult>('api_invoke', { channel, args }).catch(
    (err: unknown): IpcResult => ({
      ok: false,
      error: err instanceof Error ? err.message : String(err)
    })
  )
}

function on(channel: string, cb: (...args: unknown[]) => void): () => void {
  let disposed = false
  let unlisten: UnlistenFn | null = null

  void listen<unknown[]>(channel, (event) => {
    cb(...(Array.isArray(event.payload) ? event.payload : [event.payload]))
  })
    .then((fn) => {
      if (disposed) fn()
      else unlisten = fn
    })
    .catch(() => {
      /* 事件桥没起来时不阻断界面 */
    })

  return () => {
    disposed = true
    unlisten?.()
    unlisten = null
  }
}

function createApi(): CraftDeskApi {
  const api: CraftDeskApi = {
    servers: {
      list: () => call('servers:list'),
      stats: () => call('servers:stats'),
      detect: (dir) => call('servers:detect', dir),
      scanNetwork: (dir) => call('servers:scanNetwork', dir),
      add: (dir, config) => call('servers:add', { dir, config }),
      update: (id, patch) => call('servers:update', id, patch),
      delete: (id, mode, confirmName) => call('servers:delete', id, mode, confirmName),
      reorder: (ids) => call('servers:reorder', ids),
      ports: () => call('servers:ports'),
      counts: (id) => call('plugins:counts', id),
      minecraftIcon: (id) => call('server:minecraftIcon', id),
      setMinecraftIcon: (id, path) => call('server:setMinecraftIcon', id, path),
      create: (req) => call('server:create', req)
    },

    server: {
      start: (id) => call('server:start', id),
      stop: (id, force) => call('server:stop', id, force),
      restart: (id) => call('server:restart', id),
      command: (id, cmd) => call('server:command', id, cmd),
      logs: (id) => call('server:logs', id),
      clearLogs: (id) => call('server:clearLogs', id),
      acceptEula: (id) => call('server:acceptEula', id),
      writeStartScript: (id) => call('server:writeStartScript', id)
    },

    settings: {
      get: () => call('settings:get'),
      patch: (patch) => call('settings:patch', patch)
    },

    java: {
      detect: () => call('java:detect'),
      probe: (path) => call('java:probe', path)
    },

    python: {
      detect: (path) => call('python:detect', path),
      installMcdr: (path) => call('python:installMcdr', path)
    },

    fs: {
      list: (root, rel) => call('fs:list', root, rel),
      read: (root, rel) => call('fs:read', root, rel),
      write: (root, rel, content) => call('fs:write', root, rel, content),
      mkdir: (root, rel) => call('fs:mkdir', root, rel),
      rename: (root, rel, newName) => call('fs:rename', root, rel, newName),
      remove: (root, rel) => call('fs:delete', root, rel),
      reveal: (root, rel) => call('fs:reveal', root, rel),
      dirSize: (root, rel) => call('fs:dirSize', root, rel),
      open: (root, rel) => call('fs:openPath', root, rel)
    },

    props: {
      read: (id) => call('props:read', id),
      write: (id, entries) => call('props:write', id, entries)
    },

    players: {
      list: (id) => call('players:list', id),
      avatars: (id, players) => call('players:avatars', id, players),
      detail: (id, name, uuid) => call('players:detail', id, name, uuid),
      itemIcons: (id, ids) => call('players:itemIcons', id, ids),
      setOp: (id, name, value) => call('players:setOp', id, name, value),
      setWhitelist: (id, name, value) => call('players:setWhitelist', id, name, value),
      setBanned: (id, name, value) => call('players:setBanned', id, name, value)
    },

    plugins: {
      list: (id) => call('plugins:list', id),
      toggle: (id, path) => call('plugins:toggle', id, path),
      setEnabled: (id, paths, enabled) => call('plugins:setEnabled', id, paths, enabled),
      remove: (id, path) => call('plugins:delete', id, path)
    },

    layout: {
      get: (id) => call('layout:get', id)
    },

    configs: {
      list: (id) => call('configs:list', id)
    },

    topology: {
      get: () => call('topology:get')
    },

    network: {
      status: (id) => call('network:status', id),
      join: (id, proxyId) => call('network:join', id, proxyId),
      leave: (id) => call('network:leave', id)
    },

    map: {
      info: (id) => call('map:info', id),
      tile: (id, dim, rx, rz, step) => call('map:tile', id, dim, rx, rz, step),
      height: (id, dim, x, z) => call('map:height', id, dim, x, z),
      players: (id) => call('map:players', id),
      enableRcon: (id) => call('map:enableRcon', id),
      clear: (id) => call('map:clear', id),
      exportMap: (id, dim, mode, step) => call('map:export', id, dim, mode, step),
      exportEstimate: (id, dim, mode, step) =>
        call('map:exportEstimate', id, dim, mode, step),
      exportControl: (action) => call('map:exportControl', action),
      onExportProgress: (cb) => on('map:export-progress', (...args) => cb(args[0] as never))
    },

    mcmod: {
      relations: (req) => call('mcmod:relations', req),
      search: (query) => call('mcmod:search', query),
      downloads: (classId) => call('mcmod:downloads', classId)
    },

    registry: {
      sources: () => [...SOURCE_LIST],
      search: (source, opts) => call('registry:search', source, opts),
      versions: (source, id, filter) => call('registry:versions', source, id, filter),
      mcdrList: (force) => call('registry:mcdrList', force),
      mcdrReleases: (repository) => call('registry:mcdrReleases', repository),
      latest: (serverId, req) => call('registry:latest', serverId, req),
      compat: (serverId, items) => call('registry:compat', serverId, items),
      install: (req) => call('registry:install', req)
    },

    proxy: {
      read: (id) => call('proxy:read', id),
      write: (id, updates) => call('proxy:write', id, updates),
      writeServers: (id, servers, tryList) => call('proxy:writeServers', id, servers, tryList),
      writeForcedHosts: (id, hosts) => call('proxy:writeForcedHosts', id, hosts),
      checkBackends: (id) => call('proxy:checkBackends', id)
    },

    backups: {
      list: (id) => call('backups:list', id),
      create: (id, label) => call('backups:create', id, label),
      remove: (id, path) => call('backups:delete', id, path),
      restore: (id, path) => call('backups:restore', id, path)
    },

    versions: {
      list: (kind) => call('versions:list', kind)
    },

    app: {
      info: () => call('app:info'),
      pickDirectory: (title) => call('app:pickDirectory', title),
      readImage: (path) => call('app:readImage', path),
      fetchImage: (url) => call('app:fetchImage', url),
      readIcon: (name) => call('app:readIcon', name),
      importIcon: (serverId, srcPath) => call('app:importIcon', serverId, srcPath),
      pickFile: (title, kind) => call('app:pickFile', title, kind),
      openExternal: (url) => call('app:openExternal', url),
      openFolder: (dir) => call('shell:openFolder', dir),
      revealUserData: () => call('app:revealUserData')
    },

    window: {
      minimize: () => call('window:minimize'),
      maximize: () => call('window:maximize'),
      close: () => call('window:close'),
      isMaximized: () => call('window:isMaximized')
    },

    on: {
      log: (cb) => on('log', (...args) => cb(args[0] as never, args[1] as never)),
      status: (cb) => on('status', (...args) => cb(args[0] as never, args[1] as never)),
      stats: (cb) => on('stats', (...args) => cb(args[0] as never)),
      serversChanged: (cb) => on('servers:changed', () => cb()),
      download: (cb) => on('download:progress', (...args) => cb(args[0] as never)),
      windowState: (cb) => on('window:state', (...args) => cb(Boolean(args[0])))
    }
  }
  return api
}

export function installTauriApi(): void {
  const existing = (window as unknown as { api?: unknown }).api
  if (existing) return
  ;(window as unknown as { api: CraftDeskApi }).api = createApi()
}

export function isTauri(): boolean {
  return '__TAURI_INTERNALS__' in window
}
