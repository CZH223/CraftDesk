import React from 'react'
import { createRoot } from 'react-dom/client'
import './styles/global.css'
import './styles/promo.css'
import { App } from './App'
import { installTauriApi, isTauri } from './tauriApi'

// Electron 里由 preload 注入 window.api；Tauri 里在挂载前装上同形适配层。
if (isTauri()) installTauriApi()

const container = document.getElementById('root')
if (!container) throw new Error('找不到 #root 节点')

createRoot(container).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>
)
