<script setup lang="ts">
import { onMounted, onUnmounted, ref } from 'vue'
import { api, type AppEntryInfo, type PairedClientInfo, type ServerStatusResponse, type TuningConfig } from './api'
import OverviewTab from './components/OverviewTab.vue'
import PairingTab from './components/PairingTab.vue'
import TuningTab from './components/TuningTab.vue'
import AppsTab from './components/AppsTab.vue'

type TabId = 'overview' | 'pairing' | 'tuning' | 'apps'

const activeTab = ref<TabId>('overview')
const status = ref<ServerStatusResponse | null>(null)
const clients = ref<PairedClientInfo[]>([])
const apps = ref<AppEntryInfo[]>([])
const activeAppId = ref<string | null>(null)
const busy = ref(false)
const offlineErr = ref<string | null>(null)
const toast = ref<{ msg: string; kind: 'ok' | 'err' } | null>(null)

let toastTimer: number | undefined
let pollTimer: number | undefined

const showToast = (msg: string, kind: 'ok' | 'err' = 'ok') => {
  toast.value = { msg, kind }
  if (toastTimer) window.clearTimeout(toastTimer)
  toastTimer = window.setTimeout(() => {
    toast.value = null
  }, 3200)
}

const refreshStatus = async () => {
  try {
    status.value = await api.getStatus()
    offlineErr.value = null
  } catch (e) {
    offlineErr.value = e instanceof Error ? e.message : '无法连接到 Waydeck 服务端'
  }
}

const refreshClients = async () => {
  try {
    const res = await api.getClients()
    clients.value = res.clients
  } catch {
    // ignore transient poll error
  }
}

const refreshApps = async () => {
  try {
    const res = await api.getApps()
    apps.value = res.apps
    activeAppId.value = res.active_app_id
  } catch {
    // ignore transient poll error
  }
}

const runAction = async (fn: () => Promise<string>) => {
  busy.value = true
  try {
    const msg = await fn()
    showToast(msg, 'ok')
    await Promise.all([refreshStatus(), refreshClients(), refreshApps()])
  } catch (e) {
    showToast(e instanceof Error ? e.message : '操作失败', 'err')
  } finally {
    busy.value = false
  }
}

const onSubmitPin = (pin: string) =>
  runAction(async () => {
    const r = await api.submitPin(pin)
    return r.message || 'PIN 已提交'
  })

const onUnpair = (uid: string) =>
  runAction(async () => {
    await api.unpairClient(uid)
    return `已解除配对: ${uid}`
  })

const onSaveTuning = (patch: Partial<TuningConfig>) =>
  runAction(async () => {
    const r = await api.updateConfig(patch)
    return r.message || '调参已应用'
  })

const onLaunchApp = (appId: string) =>
  runAction(async () => {
    const r = await api.launchApp(appId)
    return r.message || `已启动 ${appId}`
  })

const onStopApp = () =>
  runAction(async () => {
    const r = await api.stopApp()
    return r.message || '已停止当前应用'
  })

const onForceIdr = () =>
  runAction(async () => {
    const r = await api.forceIdr()
    return r.message || '已触发关键帧 (IDR)'
  })

const onStopSession = () =>
  runAction(async () => {
    const r = await api.stopSession()
    return r.message || '已停止活动串流会话'
  })

const onCopyHost = async () => {
  if (!status.value) return
  const host = window.location.hostname || '127.0.0.1'
  const port = status.value.ports?.http ?? 47989
  const text = port === 47989 ? host : `${host}:${port}`
  try {
    await navigator.clipboard.writeText(text)
    showToast(`已复制 Moonlight 主机地址: ${text}`)
  } catch {
    showToast(`主机地址: ${text}`)
  }
}

onMounted(async () => {
  await Promise.all([refreshStatus(), refreshClients(), refreshApps()])
  pollTimer = window.setInterval(() => {
    refreshStatus()
    if (activeTab.value === 'pairing') refreshClients()
    if (activeTab.value === 'apps') refreshApps()
  }, 1000)
})

onUnmounted(() => {
  if (pollTimer) window.clearInterval(pollTimer)
  if (toastTimer) window.clearTimeout(toastTimer)
})
</script>

<template>
  <div class="app-shell">
    <aside class="sidebar">
      <div class="brand">
        <div class="brand-title">
          <span class="brand-dot"></span>
          <span>Waydeck</span>
        </div>
        <div class="brand-sub">Moonlight 零拷贝串流控制台</div>
      </div>

      <nav class="nav-list">
        <button class="nav-btn" :class="{ active: activeTab === 'overview' }" @click="activeTab = 'overview'">
          <span>总览与控制</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'pairing' }" @click="activeTab = 'pairing'; refreshClients()">
          <span>配对管理</span>
          <span v-if="status?.pending_pin" class="nav-badge">PIN</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'tuning' }" @click="activeTab = 'tuning'">
          <span>串流调参</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'apps' }" @click="activeTab = 'apps'; refreshApps()">
          <span>应用管理</span>
        </button>
      </nav>

      <div class="sidebar-footer">
        <div class="mono">{{ status?.hostname || 'Waydeck Host' }}</div>
        <div>已配对设备: {{ status?.paired_count ?? 0 }}</div>
      </div>
    </aside>

    <div class="main-area">
      <header class="signal-bar">
        <div class="signal-left">
          <span v-if="status?.active_session" class="status-pill live">
            <i class="pulse-dot"></i>推流中
          </span>
          <span v-else-if="status?.pending_pin" class="status-pill pending">
            <i class="pulse-dot"></i>等待输入 PIN
          </span>
          <span v-else class="status-pill">
            <i class="pulse-dot"></i>空闲待机
          </span>

          <span v-if="status" class="signal-meta mono">
            {{ status.fps.toFixed(1) }} FPS · 编码 {{ status.encode_us }} µs · {{ (status.bitrate_kbps / 1000).toFixed(1) }} Mbps
          </span>
          <span v-else-if="offlineErr" class="signal-meta" style="color: var(--danger)">
            {{ offlineErr }}
          </span>
        </div>

        <div class="signal-actions">
          <button
            v-if="status?.pending_pin && activeTab !== 'pairing'"
            class="btn btn-sm btn-primary"
            @click="activeTab = 'pairing'"
          >
            前往输入 PIN
          </button>
          <button
            v-if="status?.active_session"
            class="btn btn-sm"
            :disabled="busy"
            @click="onForceIdr"
          >
            强制 IDR
          </button>
        </div>
      </header>

      <main class="workspace">
        <template v-if="status">
          <OverviewTab
            v-if="activeTab === 'overview'"
            :status="status"
            :busy="busy"
            @force-idr="onForceIdr"
            @stop-session="onStopSession"
            @stop-app="onStopApp"
            @copy-host="onCopyHost"
          />
          <PairingTab
            v-else-if="activeTab === 'pairing'"
            :pending-pin="status.pending_pin"
            :clients="clients"
            :busy="busy"
            @submit-pin="onSubmitPin"
            @unpair="onUnpair"
            @refresh="refreshClients"
          />
          <TuningTab
            v-else-if="activeTab === 'tuning'"
            :config="status.config"
            :busy="busy"
            @save="onSaveTuning"
          />
          <AppsTab
            v-else
            :apps="apps"
            :active-app-id="activeAppId"
            :mode="status.mode"
            :busy="busy"
            @launch="onLaunchApp"
            @stop="onStopApp"
            @refresh="refreshApps"
          />
        </template>
        <div v-else class="panel empty-state">
          {{ offlineErr ? `连接失败：${offlineErr}` : '正在连接 Waydeck 服务端…' }}
        </div>
      </main>
    </div>

    <div v-if="toast" class="toast" :class="toast.kind">
      {{ toast.msg }}
    </div>
  </div>
</template>
