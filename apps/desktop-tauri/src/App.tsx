import type { ReactNode } from 'react'
import { useEffect, useMemo, useRef, useState } from 'react'
import { createPortal } from 'react-dom'

import {
  ChevronDown,
  ChevronUp,
  Clipboard,
  Eye,
  FolderOpen,
  MessageSquare,
  Minus,
  Pause,
  Pencil,
  Play,
  RefreshCw,
  Share2,
  Square,
  TriangleAlert,
  Upload,
  X,
} from 'lucide-react'

import { Button, CakeProvider, Card, CheckBox, HoverTips, LogView, ProgressBar, TextBox } from '@a1knla/cakeui'
import { getVersion } from '@tauri-apps/api/app'
import { convertFileSrc, invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { open } from '@tauri-apps/plugin-dialog'

import { DesktopSettings } from './components/DesktopSettings'
import { useAppearance } from './hooks/useAppearance'
import {
  type AppearanceSettings,
  type PeerGroup,
  type SettingsModel,
  type Snapshot,
  type Transfer,
  emptySnapshot,
  fallbackSettings,
  formatBytes,
  formatDateTime,
  formatDuration,
  formatSpeed,
  isTauriRuntime,
  percent,
  previewKind,
  transferStatus,
} from './types'

// Detect macOS once at module level. On macOS we rely on the native window
// chrome (traffic lights + drag) and skip the custom titlebar entirely.
const isMac =
  typeof navigator !== 'undefined' &&
  (navigator.platform.startsWith('Mac') || navigator.userAgent.includes('Macintosh'))

function Surface({ children, className = '' }: { children: ReactNode; className?: string }) {
  return <div className={`surface-shell ${className}`}>{children}</div>
}

function Hint({ text }: { text: string }) {
  return (
    <HoverTips className="hint-anchor" content={text} delay={0}>
      <span className="field-hint" tabIndex={0}>
        ?
      </span>
    </HoverTips>
  )
}

/** Hover detail for a transfer row, portaled above the row (fixed position). */
function TransferDetail({ transfer, x, y }: { transfer: Transfer; x: number; y: number }) {
  const done = typeof transfer.completedAt === 'number'
  // Duration counts only the actual transfer (started → completed), excluding
  // the time spent waiting for the peer to accept.
  const timed = done && typeof transfer.startedAt === 'number'
  const durMs = timed ? transfer.completedAt! - transfer.startedAt! : 0
  const avg = timed && transfer.total > 0 && durMs > 0 ? formatSpeed(transfer.total / (durMs / 1000)) : '—'
  const Line = ({ k, v }: { k: string; v: string }) => (
    <div className="row-tooltip-line">
      <span>{k}</span>
      <b>{v}</b>
    </div>
  )
  const incoming = transfer.direction === 'incoming'
  // Inline preview for a small (<10MB) completed image/video. Square box,
  // transparent background, contain; video/gif autoplay (muted, looped).
  const kind = previewKind(transfer.fileName)
  const showMedia =
    transfer.status === 7 &&
    (kind === 'image' || kind === 'video') &&
    transfer.total > 0 &&
    transfer.total < 10 * 1024 * 1024 &&
    !!transfer.revealPath
  const mediaSrc = showMedia ? convertFileSrc(transfer.revealPath!) : ''
  return createPortal(
    <div className="row-tooltip" style={{ left: x, top: y }} role="tooltip">
      {showMedia ? (
        <div className="row-tooltip-media">
          {kind === 'video' ? (
            // eslint-disable-next-line jsx-a11y/media-has-caption
            <video src={mediaSrc} autoPlay loop muted />
          ) : (
            <img src={mediaSrc} alt={transfer.fileName} />
          )}
        </div>
      ) : null}
      <div className="row-tooltip-info">
        <Line k="文件名" v={transfer.fileName || '—'} />
        <Line k="大小" v={transfer.total > 0 ? formatBytes(transfer.total) : '—'} />
        <Line k="状态" v={transferStatus(transfer.status)} />
        <Line k="类型" v={incoming ? '接收' : '发送'} />
        <Line k={incoming ? '来自' : '发往'} v={transfer.peer || transfer.host || '—'} />
        <Line k="发起时间" v={formatDateTime(transfer.createdAt) || '—'} />
        <Line k="开始时间" v={transfer.startedAt ? formatDateTime(transfer.startedAt) : '—'} />
        <Line k="完成时间" v={done ? formatDateTime(transfer.completedAt) : '—'} />
        <Line k="传输用时" v={timed ? formatDuration(durMs) : '—'} />
        <Line k="平均速度" v={avg} />
        <Line k={incoming ? '保存位置' : '来源位置'} v={transfer.localPath || '—'} />
      </div>
    </div>,
    document.getElementById('app-theme') ?? document.body
  )
}

/** Cross-platform basename for display (handles both `/` and `\` separators). */
function baseName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path
}

/** A pending send awaiting user confirmation in the send-confirm dialog. */
type PendingSend = {
  peer: PeerGroup
  paths: string[]
}

function peerLabel(peer: PeerGroup) {
  const name = peer.remark ?? peer.label
  return peer.identity ? name + ' · 频段 ' + String(peer.identity.group).padStart(3, '0') : name
}

function App() {
  const [expanded, setExpanded] = useState(false)
  const [composer, setComposer] = useState<PeerGroup | null>(null)
  const [text, setText] = useState('')
  const [waiting, setWaiting] = useState(false)
  const [snapshot, setSnapshot] = useState<Snapshot>(emptySnapshot)
  const [selectedPeerName, setSelectedPeerName] = useState('')
  const [settingsDraft, setSettingsDraft] = useState<SettingsModel>(fallbackSettings)
  const [busy, setBusy] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [notice, setNotice] = useState('')
  const [pendingSend, setPendingSend] = useState<PendingSend | null>(null)
  const [editingRemark, setEditingRemark] = useState<string | null>(null)
  const [remarkDraft, setRemarkDraft] = useState('')
  const [logsCollapsed, setLogsCollapsed] = useState(false)
  const [dragOver, setDragOver] = useState(false)
  // Hovered transfer row → its detail tooltip (portaled, positioned over the row).
  const [detail, setDetail] = useState<{ transfer: Transfer; x: number; y: number } | null>(null)
  // Latest selected peer, read inside the drag-drop handler without re-subscribing.
  const selectedPeerRef = useRef<PeerGroup | undefined>(undefined)

  const { darkMode, provider: appearance } = useAppearance(snapshot.settings)

  useEffect(() => {
    getVersion().then(async (v) => {
      await invoke('push_log', { msg: `AnyDrop ${v}` })
      await invoke('push_log', { msg: 'Proudly Crafted With CakeDesign.' })
    })
  }, [])

  // Auto-dismiss the toast notice after 5s so transient messages (e.g.
  // "收到新的剪贴板文本") don't linger.
  useEffect(() => {
    if (!notice) return
    const timer = setTimeout(() => setNotice(''), 5000)
    return () => clearTimeout(timer)
  }, [notice])

  // If the hovered transfer's row is removed (cleared / dismissed) while its
  // detail tooltip is open, mouseleave never fires — drop the tooltip here.
  useEffect(() => {
    if (detail && !snapshot.transfers.some((t) => t.key === detail.transfer.key)) {
      setDetail(null)
    }
  }, [snapshot.transfers, detail])

  useEffect(() => {
    if (!isTauriRuntime()) return
    const stop = listen<string>('desktop-notice', (event) => setNotice(event.payload))
    return () => {
      void stop.then((unlisten) => unlisten())
    }
  }, [])

  useEffect(() => {
    const suppressContextMenu = (event: MouseEvent) => event.preventDefault()
    window.addEventListener('contextmenu', suppressContextMenu)

    if (!isTauriRuntime()) {
      setNotice('浏览器预览模式：Tauri 服务接口未连接')
      return () => window.removeEventListener('contextmenu', suppressContextMenu)
    }

    void refresh()
    const unlisteners = [
      listen<Snapshot>('snapshot', (event) => {
        // Update the canonical snapshot only. Do NOT touch settingsDraft —
        // the backend's clipboard / discovery threads emit snapshots
        // frequently, and overwriting the draft here clobbers any unsaved
        // edits (notoriously: flipping the "double-copy" toggle, then having
        // it snap back the moment a clipboard event fires).
        setSnapshot(event.payload)
      }),
      listen<Transfer>('incoming-file', (event) => {
        setNotice(`收到文件请求：${event.payload.fileName}`)
      }),
      listen('text-received', () => {
        setNotice('收到新的剪贴板文本')
      }),
      listen<Transfer>('transfer-updated', (event) => {
        // Backend stopped emitting a full snapshot on every chunk-progress
        // event (too much IPC bandwidth in concurrent folder transfers), so
        // we have to fold the per-row update into snapshot.transfers
        // ourselves to keep progress bars live.
        const updated = event.payload
        setSnapshot((prev) => {
          const idx = prev.transfers.findIndex((t) => t.key === updated.key)
          let nextTransfers: Transfer[]
          if (idx >= 0) {
            nextTransfers = prev.transfers.slice()
            // Defensive merge: protect "set once" fields (localPath,
            // fileName) from being clobbered if the backend ever sends an
            // empty value mid-transfer. Observed on large transfers where
            // the "open folder" affordance would disappear after completion.
            const prevRow = nextTransfers[idx]
            nextTransfers[idx] = {
              ...updated,
              localPath: updated.localPath || prevRow.localPath,
              fileName: updated.fileName || prevRow.fileName,
            }
          } else {
            nextTransfers = [...prev.transfers, updated].sort((a, b) => a.key.localeCompare(b.key))
          }
          return { ...prev, transfers: nextTransfers }
        })
        if (updated.status === 7) {
          setNotice(`${updated.fileName} 传输完成`)
        }
      }),
    ]

    return () => {
      window.removeEventListener('contextmenu', suppressContextMenu)
      void Promise.all(unlisteners).then((items) => items.forEach((unlisten) => unlisten()))
    }
  }, [])

  const visiblePeers = useMemo(
    () =>
      expanded && snapshot.settings.crossGroupEnabled
        ? [...snapshot.peers, ...(snapshot.otherPeers ?? [])]
        : snapshot.peers,
    [expanded, snapshot.peers, snapshot.otherPeers, snapshot.settings.crossGroupEnabled]
  )
  // Only local peers can be selected automatically.
  useEffect(() => {
    if (!visiblePeers.some((peer) => peer.name === selectedPeerName)) {
      setSelectedPeerName(snapshot.peers[0]?.name ?? '')
    }
  }, [selectedPeerName, visiblePeers, snapshot.peers])

  const selectedPeer = visiblePeers.find((peer) => peer.name === selectedPeerName)
  const otherGroup = selectedPeer?.name.startsWith('other:')
  const textTooLong = new TextEncoder().encode(text).length > 65536
  selectedPeerRef.current = composer || pendingSend ? undefined : selectedPeer

  // Drag-and-drop upload: dropping file(s)/folder(s) onto the window stages
  // them in the send-confirm dialog (same path as the pick buttons; the backend
  // walks files + folders alike). Subscribed once; reads the current peer via a
  // ref so we don't re-subscribe on every selection change.
  useEffect(() => {
    if (!isTauriRuntime()) return
    const unlisten = getCurrentWebview().onDragDropEvent((event) => {
      const payload = event.payload
      if (payload.type === 'enter' || payload.type === 'over') {
        setDragOver(true)
      } else if (payload.type === 'leave') {
        setDragOver(false)
      } else if (payload.type === 'drop') {
        setDragOver(false)
        const paths = payload.paths ?? []
        if (paths.length === 0) return
        const peer = selectedPeerRef.current
        if (!peer || peer.identity === null) {
          setNotice('请先在左侧选择一个设备，再拖入文件')
          return
        }
        setPendingSend({ peer, paths })
      }
    })
    return () => {
      void unlisten.then((u) => u())
    }
  }, [])

  async function runCommand<T>(command: string, args?: Record<string, unknown>) {
    if (!isTauriRuntime()) {
      setNotice('需要在 Tauri 桌面窗口中执行此操作')
      return undefined as T
    }

    setBusy(true)
    setNotice('')
    try {
      const next = await invoke<T>(command, args)
      if (next && typeof next === 'object' && 'running' in next) {
        const snap = next as unknown as Snapshot
        setSnapshot(snap)
        setSettingsDraft(snap.settings)
      }
      return next
    } catch (error) {
      setNotice(error instanceof Error ? error.message : String(error))
      throw error
    } finally {
      setBusy(false)
    }
  }

  async function refresh() {
    if (!isTauriRuntime()) {
      setNotice('浏览器预览模式：Tauri 服务接口未连接')
      return
    }

    // Keep the spinner up for at least one full 200ms turn so the animation
    // reads as a deliberate, lively refresh even when the round-trip is instant.
    setRefreshing(true)
    const started = Date.now()
    try {
      // Trigger a fresh discovery broadcast; ignore errors if service is offline.
      try {
        await invoke<Snapshot>('refresh_peers')
      } catch {}
      const next = await invoke<Snapshot>('get_snapshot')
      setSnapshot(next)
      setSettingsDraft(next.settings)
    } finally {
      const wait = Math.max(0, 200 - (Date.now() - started))
      setTimeout(() => setRefreshing(false), wait)
    }
  }

  async function toggleService() {
    await runCommand<Snapshot>(snapshot.running ? 'stop_service' : 'start_service')
  }

  async function saveSettings() {
    await runCommand<Snapshot>('save_settings', { settings: settingsDraft })
    setNotice('设置已保存')
  }

  async function saveAppearance(change: Partial<AppearanceSettings>) {
    const saved = await invoke<Snapshot>('save_settings', { settings: { ...snapshot.settings, ...change } })
    setSnapshot(saved)
    setSettingsDraft((draft) => ({ ...draft, ...change }))
  }

  /**
   * Flip a boolean setting and persist it immediately.
   *
   * Booleans behave like switches — users expect them to take effect on
   * click, not after a separate "save" step. We commit straight against
   * `snapshot.settings` (the last-saved values) so that any in-progress
   * draft edits (ports, group id, display name) are not accidentally
   * persisted alongside.
   */
  async function setBoolSetting(
    key:
      | 'sendClipboardEnabled'
      | 'receiveClipboardEnabled'
      | 'sendOnlyOnDoubleCopy'
      | 'syncImageEnabled'
      | 'crossGroupEnabled'
      | 'clipboardPopupEnabled'
      | 'suppressPopupInGame'
      | 'darkMode',
    value: boolean
  ) {
    const next = { ...snapshot.settings, [key]: value }
    setSettingsDraft((draft) => ({ ...draft, [key]: value }))
    await runCommand<Snapshot>('save_settings', { settings: next })
  }

  // Pick file(s) or a folder, then stage them in the send-confirm dialog rather
  // than firing off immediately — guards against accidental sends.
  async function stageSend(directory: boolean) {
    if (!selectedPeer) {
      return
    }
    const selected = await open({ multiple: !directory, directory })
    const paths = Array.isArray(selected) ? selected : selected ? [selected] : []
    if (paths.length === 0) {
      return
    }
    setPendingSend({
      peer: selectedPeer,
      paths,
    })
  }

  async function confirmSend() {
    if (!pendingSend) {
      return
    }
    const { peer, paths } = pendingSend
    setPendingSend(null)
    await runCommand<Snapshot>('send_paths', {
      hosts: peer.hosts,
      paths,
      selected: peer.identity,
      cross: peer.name.startsWith('other:'),
    })
  }

  async function sendText() {
    if (!composer?.identity || waiting || !text.trim()) return
    const peer = composer
    setWaiting(true)
    setComposer(null)
    setText('')
    setNotice('等待 ' + peerLabel(peer) + ' 接收文本')
    try {
      await invoke('send_group_text', { hosts: peer.hosts, selected: peer.identity, text })
      setNotice(peerLabel(peer) + ' 已接收文本')
    } catch (error) {
      setNotice(String(error))
    } finally {
      setWaiting(false)
    }
  }

  async function setDefaultSaveDir() {
    const picked = await open({ multiple: false, directory: true })
    if (typeof picked === 'string') {
      const next = { ...snapshot.settings, defaultSaveDir: picked }
      setSettingsDraft((draft) => ({ ...draft, defaultSaveDir: picked }))
      await runCommand<Snapshot>('save_settings', { settings: next })
    }
  }

  function beginEditRemark(peerName: string, current: string) {
    setEditingRemark(peerName)
    setRemarkDraft(current)
  }

  async function commitRemark(peerName: string) {
    setEditingRemark(null)
    // `peerName` is the group key — now the peer's IP address.
    await runCommand<Snapshot>('set_peer_remark', { peerKey: peerName, remark: remarkDraft.trim() })
  }

  async function runWindowAction(event: React.MouseEvent, action: 'close' | 'minimize' | 'toggleMaximize') {
    event.stopPropagation()
    if (!isTauriRuntime()) {
      setNotice('窗口控制需要在 Tauri 桌面窗口中使用')
      return
    }

    const appWindow = getCurrentWindow()
    if (action === 'minimize') {
      await appWindow.minimize()
      return
    }
    if (action === 'toggleMaximize') {
      await appWindow.toggleMaximize()
      return
    }
    await appWindow.close()
  }

  // Pending incoming offers are handled by the native receive popup now, so the
  // main window only lists transfers that have moved past the decision stage.
  // Pending offers (status 1) live in the receive popup; here we list the rest,
  // newest first.
  const transfers = snapshot.transfers
    .filter((transfer) => transfer.status !== 1)
    .sort((a, b) => b.createdAt - a.createdAt)
  const selectedPeerHosts = selectedPeer?.hosts.join(' / ') ?? '等待设备发现'

  return (
    <CakeProvider id="app-theme" className="app-theme" {...appearance}>
      <main className="app-shell">
        {detail
          ? (() => {
              const live = transfers.find((t) => t.key === detail.transfer.key) ?? detail.transfer
              return <TransferDetail transfer={live} x={detail.x} y={detail.y} />
            })()
          : null}
        {dragOver ? (
          <div className="drop-overlay" aria-hidden="true">
            <div className="drop-overlay-card">
              <Upload size={28} />
              <strong>
                {selectedPeer ? `拖放以发送到 ${selectedPeer.remark ?? selectedPeer.label}` : '请先选择左侧设备'}
              </strong>
            </div>
          </div>
        ) : null}
        {isMac ? (
          // macOS: fullSizeContentView via titleBarStyle=Overlay.  Native traffic
          // lights float over the top-left of the webview; we just need a thin
          // drag region that clears them. No title text, no border — keep it
          // visually invisible so the webview content meets the window edge.
          <header
            className="window-titlebar window-titlebar--mac"
            data-tauri-drag-region
            onDoubleClick={(e) => void runWindowAction(e, 'toggleMaximize')}
          />
        ) : (
          <header
            className="window-titlebar"
            data-tauri-drag-region
            onDoubleClick={(e) => void runWindowAction(e, 'toggleMaximize')}
            onContextMenu={(e) => {
              // Surface the native window system menu (frameless windows have none
              // by default). The global contextmenu suppressor blocks the web menu.
              e.preventDefault()
              if (isTauriRuntime()) void invoke('show_window_menu')
            }}
          >
            <div className="window-title" data-tauri-drag-region />
            <div className="window-controls">
              <button
                aria-label="最小化"
                className="window-control"
                type="button"
                onClick={(e) => void runWindowAction(e, 'minimize')}
              >
                <Minus size={13} strokeWidth={1.5} />
              </button>
              <button
                aria-label="最大化或还原"
                className="window-control"
                type="button"
                onClick={(e) => void runWindowAction(e, 'toggleMaximize')}
              >
                <Square size={11} strokeWidth={1.5} />
              </button>
              <button
                aria-label="关闭"
                className="window-control close"
                type="button"
                onClick={(e) => void runWindowAction(e, 'close')}
              >
                <X size={13} strokeWidth={1.5} />
              </button>
            </div>
          </header>
        )}

        {notice ? (
          <div className="notice" role="status">
            {notice}
          </div>
        ) : null}

        {composer ? (
          <section className="dialog-backdrop" role="dialog" aria-label="发送文本" aria-modal="true">
            <div className="dialog">
              <div className="section-heading">
                <span>发送到 {peerLabel(composer)}</span>
              </div>
              <div className="dialog-list">
                <textarea
                  className="group-text"
                  aria-label="文本内容"
                  autoFocus
                  value={text}
                  placeholder="输入或粘贴文本"
                  onChange={(event) => setText(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === 'Escape') {
                      setComposer(null)
                      setText('')
                    }
                  }}
                />
              </div>
              <div className="card-footer">
                {textTooLong ? <small>文本超过 64 KB</small> : null}
                <Button
                  type="button"
                  onClick={() => {
                    setComposer(null)
                    setText('')
                  }}
                >
                  取消
                </Button>
                <Button
                  type="button"
                  variant="primary"
                  disabled={waiting || !text.trim() || textTooLong}
                  onClick={() => void sendText()}
                >
                  确认发送
                </Button>
              </div>
            </div>
          </section>
        ) : null}

        {pendingSend ? (
          <section className="dialog-backdrop" aria-live="polite">
            <div className="dialog">
              <div className="section-heading">
                <span>确认发送</span>
                <small>{pendingSend.paths.length} 个项目</small>
              </div>
              <div className="dialog-list">
                <article className="request-row">
                  <div className="row-main">
                    <strong>发送到 {peerLabel(pendingSend.peer)}</strong>
                    <span>共 {pendingSend.paths.length} 个项目</span>
                  </div>
                </article>
                {pendingSend.paths.slice(0, 8).map((path) => (
                  <div className="confirm-path" key={path} title={path}>
                    {baseName(path)}
                  </div>
                ))}
                {pendingSend.paths.length > 8 ? (
                  <div className="confirm-path confirm-path--more">… 等 {pendingSend.paths.length} 个</div>
                ) : null}
              </div>
              <div className="card-footer">
                <Button className="button" type="button" onClick={() => setPendingSend(null)}>
                  取消
                </Button>
                <Button
                  variant="primary"
                  className="button"
                  type="button"
                  disabled={busy}
                  onClick={() => void confirmSend()}
                >
                  <Upload size={15} />
                  确认发送
                </Button>
              </div>
            </div>
          </section>
        ) : null}

        <section className="app-window">
          <header className="content-header">
            <div className="app-identity">
              <span className={snapshot.running ? 'status-dot status-dot--on' : 'status-dot'} />
              <div className="status-text">
                <div className="status-title">{snapshot.running ? '服务运行中' : '服务未启动'}</div>
                <p>{snapshot.statusText}</p>
              </div>
            </div>
            <div className="content-actions">
              <Button className="button" type="button" disabled={busy} onClick={toggleService}>
                {snapshot.running ? <Square size={15} /> : <Play size={15} />}
                {snapshot.running ? '停止服务' : '启动服务'}
              </Button>
            </div>
          </header>

          <div className="content-grid">
            <Surface className="device-pane">
              <Card padding="none" className="card full-height">
                <div className="section-heading">
                  <span>设备</span>
                  <Button
                    variant="ghost"
                    className="icon-button"
                    type="button"
                    aria-label="刷新"
                    title="刷新设备列表"
                    onClick={() => void refresh()}
                  >
                    <RefreshCw size={14} className={refreshing ? 'spin' : undefined} />
                  </Button>
                </div>
                <div className="device-list">
                  {snapshot.settings.crossGroupEnabled ? (
                    <span className="group-heading">
                      本频段 · {String(snapshot.settings.groupIdentity).padStart(3, '0')}
                    </span>
                  ) : null}
                  {snapshot.peers.length === 0 ? (
                    <p className="empty">暂无设备。开启服务后会自动发现同一网络中运行 AnyDrop 的设备。</p>
                  ) : (
                    snapshot.peers.map((peer) => (
                      <div
                        className={peer.name === selectedPeerName ? 'device-row selected' : 'device-row'}
                        key={peer.name}
                        onClick={() => setSelectedPeerName(peer.name)}
                      >
                        <span className="device-dot" />
                        <span className="row-main">
                          {editingRemark === peer.name ? (
                            <TextBox
                              className="remark-input"
                              autoFocus
                              value={remarkDraft}
                              placeholder={peer.label}
                              onClick={(e) => e.stopPropagation()}
                              onChange={(e) => setRemarkDraft(e.target.value)}
                              onKeyDown={(e) => {
                                if (e.key === 'Enter') void commitRemark(peer.name)
                                if (e.key === 'Escape') setEditingRemark(null)
                              }}
                              onBlur={() => void commitRemark(peer.name)}
                            />
                          ) : (
                            <strong>{peer.remark ?? peer.label}</strong>
                          )}
                          <small>{peer.identity === null ? '需要升级对方的 AnyDrop' : peer.hosts.join(' / ')}</small>
                        </span>
                        <Button
                          variant="ghost"
                          className="icon-button device-remark-edit"
                          type="button"
                          aria-label="备注"
                          title="设置本地备注名"
                          onClick={(e) => {
                            e.stopPropagation()
                            beginEditRemark(peer.name, peer.remark ?? '')
                          }}
                        >
                          <Pencil size={13} />
                        </Button>
                      </div>
                    ))
                  )}
                  {snapshot.settings.crossGroupEnabled ? (
                    <>
                      <Button
                        className="group-toggle"
                        variant="ghost"
                        aria-expanded={expanded}
                        onClick={() => setExpanded(!expanded)}
                      >
                        其他频段 · {snapshot.otherPeers?.length ?? 0}
                        {expanded ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
                      </Button>
                      {expanded && !snapshot.otherPeers?.length ? (
                        <p className="empty">暂无开启跨频段收发的设备</p>
                      ) : null}
                      {expanded
                        ? snapshot.otherPeers?.map((peer) => (
                            <button
                              type="button"
                              key={peer.name}
                              className={peer.name === selectedPeerName ? 'device-row selected' : 'device-row'}
                              aria-pressed={peer.name === selectedPeerName}
                              onClick={() => setSelectedPeerName(peer.name)}
                            >
                              <Share2 size={14} />
                              <span className="row-main">
                                <strong>{peer.label}</strong>
                                <small>{peer.hosts.join(' / ')}</small>
                              </span>
                              <span className="group-number">{String(peer.identity?.group).padStart(3, '0')}</span>
                            </button>
                          ))
                        : null}
                    </>
                  ) : null}
                </div>
              </Card>
            </Surface>

            <div className={`main-stack main-stack--with-log${logsCollapsed ? ' main-stack--log-collapsed' : ''}`}>
              <Surface>
                <Card padding="none" className="card send-card">
                  <div className="target-row">
                    <div className="target-icon">
                      <Share2 size={18} />
                    </div>
                    <div className="row-main">
                      <strong>
                        {selectedPeer ? (otherGroup ? peerLabel(selectedPeer) : selectedPeer.label) : '选择左侧设备'}
                      </strong>
                      <span>{selectedPeerHosts}</span>
                    </div>
                  </div>
                  <div className="send-actions">
                    <Button
                      variant="primary"
                      className="button"
                      type="button"
                      disabled={!selectedPeer || selectedPeer.identity === null || busy}
                      onClick={() => void stageSend(false)}
                    >
                      <Upload size={16} />
                      选择文件
                    </Button>
                    <Button
                      className="button"
                      type="button"
                      disabled={!selectedPeer || selectedPeer.identity === null || busy}
                      onClick={() => void stageSend(true)}
                    >
                      <FolderOpen size={16} />
                      选择文件夹
                    </Button>
                    {otherGroup && selectedPeer ? (
                      <Button
                        className="button"
                        type="button"
                        disabled={busy || waiting}
                        onClick={() => setComposer(selectedPeer)}
                      >
                        <MessageSquare size={16} />
                        发送文本
                      </Button>
                    ) : (
                      <Button
                        className="button hotkey-host"
                        type="button"
                        disabled={!snapshot.running || busy}
                        title="群发给本频段所有兼容设备"
                        onClick={() => void runCommand<Snapshot>('send_clipboard_now')}
                      >
                        <Clipboard size={16} />
                        群发剪贴板
                      </Button>
                    )}
                  </div>
                </Card>
              </Surface>

              <Surface>
                <Card padding="none" className="card transfers-card">
                  <div className="section-heading">
                    <span>
                      最近传输
                      <Hint text="时间降序排列" />
                    </span>
                    <div className="heading-actions">
                      <Button
                        variant="ghost"
                        className="button clear-on-hover"
                        type="button"
                        style={{ fontSize: 12, minHeight: 26, padding: '0 8px' }}
                        onClick={() => void runCommand<Snapshot>('clear_transfers')}
                      >
                        清空
                      </Button>
                      <small>{transfers.length} 条记录</small>
                    </div>
                  </div>
                  {transfers.length === 0 ? (
                    <p className="empty">暂无传输记录。</p>
                  ) : (
                    <div className="transfer-list">
                      {transfers.map((transfer) => (
                        <article
                          className={`transfer-row${transfer.error ? ' transfer-row--error' : ''}${
                            transfer.status === 7 ? ' transfer-row--done' : ''
                          }`}
                          key={transfer.key}
                          onMouseEnter={(e) => {
                            const r = e.currentTarget.getBoundingClientRect()
                            setDetail({ transfer, x: r.left, y: r.top })
                          }}
                          onMouseLeave={() => setDetail(null)}
                        >
                          <div className="row-main">
                            <strong>{transfer.fileName}</strong>
                            <span>
                              {transfer.direction === 'incoming' ? '接收' : '发送'} · {transferStatus(transfer.status)}
                              {transfer.crossGroup != null
                                ? ' · 频段 ' + String(transfer.crossGroup).padStart(3, '0')
                                : ''}
                              {/* Transferred-bytes counter only while active (in-progress /
                                paused); otherwise just the total size. */}
                              {transfer.status === 4 || transfer.status === 9
                                ? ` · ${formatBytes(transfer.progress)} / ${formatBytes(transfer.total)}`
                                : transfer.total > 0
                                  ? ` · ${formatBytes(transfer.total)}`
                                  : ''}
                              {transfer.status === 4 && transfer.speedBps > 0
                                ? ` · ${formatSpeed(transfer.speedBps)}`
                                : ''}
                            </span>
                            {transfer.error ? (
                              <span className="transfer-error" title={transfer.error}>
                                <TriangleAlert size={12} />
                                {transfer.error}
                              </span>
                            ) : null}
                          </div>
                          {/* Progress bar only while active (in-progress / paused); an
                            empty spacer otherwise keeps the grid column aligned. */}
                          {transfer.status === 4 || transfer.status === 9 ? (
                            <ProgressBar
                              className="progress-track"
                              value={percent(transfer)}
                              max={100}
                              aria-label="传输进度"
                            />
                          ) : (
                            <div className="progress-track progress-track--empty" />
                          )}
                          <div className="row-actions">
                            {/* Awaiting accept (status=10): Cancel only.
                              In-flight (status=4): Pause + Cancel.
                              Paused (status=9): Resume + Cancel.
                              Terminal (5/6/7/2): Open folder + Dismiss. */}
                            {transfer.status === 10 ? (
                              <Button
                                variant="ghost"
                                className="icon-button"
                                type="button"
                                aria-label="取消"
                                title="取消发送"
                                onClick={() =>
                                  void runCommand<Snapshot>('cancel_transfer', {
                                    transferKey: transfer.key,
                                  })
                                }
                              >
                                <X size={15} />
                              </Button>
                            ) : transfer.status === 4 ? (
                              <>
                                <Button
                                  variant="ghost"
                                  className="icon-button"
                                  type="button"
                                  aria-label="暂停"
                                  title="暂停"
                                  onClick={() =>
                                    void runCommand<Snapshot>('pause_transfer', {
                                      transferKey: transfer.key,
                                    })
                                  }
                                >
                                  <Pause size={15} />
                                </Button>
                                <Button
                                  variant="ghost"
                                  className="icon-button"
                                  type="button"
                                  aria-label="取消"
                                  title="取消传输"
                                  onClick={() =>
                                    void runCommand<Snapshot>('cancel_transfer', {
                                      transferKey: transfer.key,
                                    })
                                  }
                                >
                                  <X size={15} />
                                </Button>
                              </>
                            ) : transfer.status === 9 ? (
                              <>
                                <Button
                                  variant="ghost"
                                  className="icon-button"
                                  type="button"
                                  aria-label="继续"
                                  title="继续传输"
                                  onClick={() =>
                                    void runCommand<Snapshot>('resume_transfer', {
                                      transferKey: transfer.key,
                                    })
                                  }
                                >
                                  <Play size={15} />
                                </Button>
                                <Button
                                  variant="ghost"
                                  className="icon-button"
                                  type="button"
                                  aria-label="取消"
                                  title="取消传输"
                                  onClick={() =>
                                    void runCommand<Snapshot>('cancel_transfer', {
                                      transferKey: transfer.key,
                                    })
                                  }
                                >
                                  <X size={15} />
                                </Button>
                              </>
                            ) : (
                              <>
                                {transfer.status === 7 && previewKind(transfer.fileName) !== 'other' ? (
                                  <Button
                                    className="icon-button"
                                    type="button"
                                    aria-label="速览"
                                    title="速览此文件"
                                    onClick={() =>
                                      void runCommand<void>('preview_file', {
                                        transferKey: transfer.key,
                                      })
                                    }
                                  >
                                    <Eye size={15} />
                                  </Button>
                                ) : null}
                                {transfer.localPath ? (
                                  <Button
                                    className="icon-button"
                                    type="button"
                                    aria-label="打开所在目录"
                                    title="打开所在目录并选中"
                                    onClick={() =>
                                      void runCommand<void>('open_transfer_folder', {
                                        transferKey: transfer.key,
                                      })
                                    }
                                  >
                                    <FolderOpen size={15} />
                                  </Button>
                                ) : null}
                                <Button
                                  className="icon-button"
                                  type="button"
                                  aria-label="从列表移除"
                                  title="从列表移除"
                                  onClick={() =>
                                    void runCommand<Snapshot>('dismiss_transfer', {
                                      transferKey: transfer.key,
                                    })
                                  }
                                >
                                  <X size={15} />
                                </Button>
                              </>
                            )}
                          </div>
                        </article>
                      ))}
                    </div>
                  )}
                </Card>
              </Surface>
              <Surface>
                <Card padding="none" className="card log-card">
                  <div className="section-heading">
                    <span>日志</span>
                    <div className="heading-actions">
                      {!logsCollapsed ? (
                        <Button
                          variant="ghost"
                          className="button clear-on-hover"
                          type="button"
                          style={{ fontSize: 12, minHeight: 26, padding: '0 8px' }}
                          onClick={() => void runCommand<Snapshot>('clear_logs')}
                        >
                          清空
                        </Button>
                      ) : null}
                      <Button
                        variant="ghost"
                        className="icon-button"
                        type="button"
                        aria-label={logsCollapsed ? '展开日志' : '收起日志'}
                        title={logsCollapsed ? '展开' : '收起'}
                        onClick={() => setLogsCollapsed((v) => !v)}
                      >
                        {logsCollapsed ? <ChevronUp size={15} /> : <ChevronDown size={15} />}
                      </Button>
                    </div>
                  </div>
                  {!logsCollapsed ? (
                    <LogView className="log-list" aria-label="运行日志">
                      {snapshot.logs.length === 0 ? (
                        <p className="empty">暂无日志。</p>
                      ) : (
                        snapshot.logs.map((entry, i) => (
                          <div className="log-entry" key={i}>
                            {entry}
                          </div>
                        ))
                      )}
                    </LogView>
                  ) : null}
                </Card>
              </Surface>
            </div>

            {/* settings-pane--busy: dims and disables interaction during any
              in-flight backend call.  Saving a setting that requires a
              service restart (most of the toggles do) takes a couple of
              seconds — disable everything until it's done so the user
              doesn't queue up a second change while the first is mid-flight. */}
            <Surface className={`settings-pane${busy ? ' settings-pane--busy' : ''}`}>
              <Card padding="none" className="card full-height">
                <div className="settings-scroll">
                  <CheckBox
                    className="toggle-row"
                    checked={darkMode}
                    onChange={(event) => void setBoolSetting('darkMode', event.target.checked)}
                  >
                    深色模式
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.sendClipboardEnabled}
                    onChange={(event) => void setBoolSetting('sendClipboardEnabled', event.target.checked)}
                  >
                    发送本机剪贴板
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.receiveClipboardEnabled}
                    onChange={(event) => void setBoolSetting('receiveClipboardEnabled', event.target.checked)}
                  >
                    接收远端剪贴板
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.sendOnlyOnDoubleCopy}
                    onChange={(event) => void setBoolSetting('sendOnlyOnDoubleCopy', event.target.checked)}
                  >
                    仅双击复制时发送
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.syncImageEnabled}
                    onChange={(event) => void setBoolSetting('syncImageEnabled', event.target.checked)}
                  >
                    同步剪贴板图片
                    <Hint text="最大 64MB" />
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.clipboardPopupEnabled}
                    onChange={(event) => void setBoolSetting('clipboardPopupEnabled', event.target.checked)}
                  >
                    收到剪贴板时弹窗提示
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={snapshot.settings.suppressPopupInGame}
                    onChange={(event) => void setBoolSetting('suppressPopupInGame', event.target.checked)}
                  >
                    全屏游戏时不弹窗
                    <Hint text="包含无边框全屏、独占全屏" />
                  </CheckBox>
                  <CheckBox
                    className="toggle-row"
                    checked={!!snapshot.settings.crossGroupEnabled}
                    onChange={(event) => void setBoolSetting('crossGroupEnabled', event.target.checked)}
                  >
                    允许跨频段收发
                    <Hint text="双方开启后互相可见。文件和文本需逐次确认，不同步剪贴板。" />
                  </CheckBox>
                  <label className="field">
                    <span>默认保存目录</span>
                    <div className="field-row">
                      <TextBox
                        type="text"
                        readOnly
                        value={snapshot.settings.defaultSaveDir}
                        title={snapshot.settings.defaultSaveDir}
                      />
                      <Button
                        className="icon-button"
                        type="button"
                        aria-label="打开目录"
                        title="打开所在目录"
                        onClick={() =>
                          void runCommand<void>('open_directory', { path: snapshot.settings.defaultSaveDir })
                        }
                      >
                        <FolderOpen size={15} />
                      </Button>
                      <Button className="button" type="button" disabled={busy} onClick={() => void setDefaultSaveDir()}>
                        更改
                      </Button>
                    </div>
                  </label>
                  <label className="field">
                    <span>本机外显名</span>
                    <TextBox
                      type="text"
                      placeholder={snapshot.settings.displayName || '（系统主机名）'}
                      value={settingsDraft.displayName}
                      onChange={(event) => setSettingsDraft({ ...settingsDraft, displayName: event.target.value })}
                    />
                  </label>
                  {/* 频段（旧称组 ID，0-255）+ 只读端口（双端必须对齐，写死不可改），
                    各占一格。 */}
                  <div className="port-grid">
                    <label className="field">
                      <span>
                        频段
                        <Hint text="只有频段相同，才能互相发现" />
                      </span>
                      <TextBox
                        className="band-input"
                        type="text"
                        inputMode="numeric"
                        // Always show three digits, zero-padded (e.g. 007).
                        value={String(settingsDraft.groupIdentity).padStart(3, '0')}
                        onChange={(event) => {
                          // Keep the last three digits typed; clamp to 0-255.
                          const digits = event.target.value.replace(/\D/g, '').slice(-3)
                          const value = Math.min(255, Number(digits || 0))
                          setSettingsDraft({ ...settingsDraft, groupIdentity: value })
                        }}
                      />
                    </label>
                    <label className="field">
                      <span>发现端口</span>
                      <div className="static-value">{snapshot.settings.discoveryPort}</div>
                    </label>
                    <label className="field">
                      <span>数据端口</span>
                      <div className="static-value">{snapshot.settings.dataPort}</div>
                    </label>
                  </div>
                </div>
                <div className="settings-footer">
                  <DesktopSettings
                    disabled={busy}
                    settings={snapshot.settings}
                    onAppearanceChange={saveAppearance}
                    hasTransfers={snapshot.transfers.some((transfer) => [1, 3, 4, 9, 10].includes(transfer.status))}
                  />
                  <Button className="button full-width" type="button" disabled={busy} onClick={saveSettings}>
                    保存设置
                  </Button>
                </div>
              </Card>
            </Surface>
          </div>
        </section>
      </main>
    </CakeProvider>
  )
}

export default App
