<script setup lang="ts">
import { onMounted, onUnmounted, ref } from 'vue'
import {
  api,
  type AppEntryInfo,
  type GpuConfigPatch,
  type GpuStatusResponse,
  type McpConfigPatch,
  type McpStatusResponse,
  type PairedClientInfo,
  type PluginEntryInfo,
  type RateControlStrategy,
  type RegistryPluginInfo,
  type ResolutionPreset,
  type ServerStatusResponse,
  type TuningConfig,
  type UpsertAppPayload,
} from './api'
import OverviewTab from './components/OverviewTab.vue'
import GpuTab from './components/GpuTab.vue'
import PairingTab from './components/PairingTab.vue'
import TuningTab from './components/TuningTab.vue'
import AppsTab from './components/AppsTab.vue'
import PluginsTab from './components/PluginsTab.vue'
import McpTab from './components/McpTab.vue'

type TabId = 'overview' | 'gpu' | 'pairing' | 'tuning' | 'apps' | 'plugins' | 'mcp'

const activeTab = ref<TabId>('overview')
const status = ref<ServerStatusResponse | null>(null)
const gpuInfo = ref<GpuStatusResponse | null>(null)
const clients = ref<PairedClientInfo[]>([])
const apps = ref<AppEntryInfo[]>([])
const appsConfigPath = ref('')
const activeAppId = ref<string | null>(null)
const plugins = ref<PluginEntryInfo[]>([])
const pluginSearchPaths = ref<string[]>([])
const activePluginId = ref<string | null>(null)
const registryPlugins = ref<RegistryPluginInfo[]>([])
const registryUrl = ref('')
const registryLoading = ref(false)
const registryError = ref<string | null>(null)
const mcpStatus = ref<McpStatusResponse | null>(null)
const mcpTabRef = ref<InstanceType<typeof McpTab> | null>(null)
const theme = ref<'dark' | 'light'>('dark')
const busy = ref(false)
const offlineErr = ref<string | null>(null)
const toast = ref<{ msg: string; kind: 'ok' | 'err' } | null>(null)

const applyTheme = (next: 'dark' | 'light') => {
  theme.value = next
  document.documentElement.setAttribute('data-theme', next)
  const meta = document.querySelector('meta[name="theme-color"]')
  if (meta) meta.setAttribute('content', next === 'light' ? '#eef3f8' : '#0b1119')
  try {
    localStorage.setItem('waydeck-theme', next)
  } catch {
    // ignore storage errors
  }
}

const toggleTheme = () => {
  applyTheme(theme.value === 'dark' ? 'light' : 'dark')
}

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

const refreshGpu = async () => {
  try {
    gpuInfo.value = await api.getGpu()
  } catch (e) {
    showToast(e instanceof Error ? e.message : '探测 GPU 失败', 'err')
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
    appsConfigPath.value = res.config_path ?? ''
    activeAppId.value = res.active_app_id
  } catch {
    // ignore transient poll error
  }
}

const refreshPlugins = async () => {
  try {
    const res = await api.getPlugins()
    plugins.value = res.plugins
    pluginSearchPaths.value = res.search_paths
    activePluginId.value = res.active_plugin_id
  } catch {
    // ignore transient poll error
  }
}

const refreshRegistry = async () => {
  registryLoading.value = true
  registryError.value = null
  try {
    const res = await api.getPluginRegistry()
    registryPlugins.value = res.plugins
    registryUrl.value = res.registry_url
  } catch (e) {
    registryError.value = e instanceof Error ? e.message : '拉取官方索引失败'
  } finally {
    registryLoading.value = false
  }
}

const refreshMcp = async () => {
  try {
    mcpStatus.value = await api.getMcp()
  } catch {
    // ignore transient poll error
  }
}

const runAction = async (fn: () => Promise<string>) => {
  busy.value = true
  try {
    const msg = await fn()
    showToast(msg, 'ok')
    await Promise.all([refreshStatus(), refreshClients(), refreshApps(), refreshPlugins(), refreshMcp()])
  } catch (e) {
    showToast(e instanceof Error ? e.message : '操作失败', 'err')
  } finally {
    busy.value = false
  }
}

const onSaveGpu = (patch: GpuConfigPatch) =>
  runAction(async () => {
    const r = await api.updateGpuConfig(patch)
    gpuInfo.value = r
    return r.message || 'GPU 配置已保存'
  })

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

const onChangeStrategy = (strategy: RateControlStrategy) =>
  onSaveTuning({ rate_control_strategy: strategy })

const onChangeResolution = (preset: ResolutionPreset) =>
  onSaveTuning({ resolution_preset: preset })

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

const onSaveApp = (payload: UpsertAppPayload) =>
  runAction(async () => {
    const r = await api.saveApp(payload)
    return r.message || `已保存应用 ${payload.id}`
  })

const onDeleteApp = (appId: string) =>
  runAction(async () => {
    const r = await api.deleteApp(appId)
    return r.message || `已删除应用 ${appId}`
  })

const onLaunchPlugin = (pluginId: string) =>
  runAction(async () => {
    const r = await api.launchPlugin(pluginId)
    return r.message || `已启动插件 ${pluginId}`
  })

const onStopPlugin = () =>
  runAction(async () => {
    const r = await api.stopPlugin()
    return r.message || '已停止当前插件'
  })

const onReloadPlugins = () =>
  runAction(async () => {
    const r = await api.reloadPlugins()
    return r.message || `已扫描到 ${r.count} 个插件`
  })

const onInstallPlugin = (payload: { url: string; id?: string; official?: boolean }) =>
  runAction(async () => {
    const r = await api.installPlugin(payload)
    await refreshRegistry()
    return r.message || `已安装插件 ${r.id}`
  })

const onUninstallPlugin = (pluginId: string) =>
  runAction(async () => {
    const r = await api.uninstallPlugin(pluginId)
    await refreshRegistry()
    return r.message || `已卸载插件 ${pluginId}`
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

const onSaveMcp = (patch: McpConfigPatch) =>
  runAction(async () => {
    const r = await api.updateMcpConfig(patch)
    mcpStatus.value = r
    return r.message || 'MCP 配置已保存'
  })

const onTestMcp = () =>
  runAction(async () => {
    const r = await api.testMcp()
    mcpTabRef.value?.setTestResult(r)
    return r.message || 'MCP 自检通过'
  })

const onStopDebugSession = (sessionId: string) =>
  runAction(async () => {
    const r = await api.stopMcpDebugSession(sessionId)
    return r.message || `已停止调试会话 ${sessionId}`
  })

const onStopAllDebugSessions = () =>
  runAction(async () => {
    const r = await api.stopAllMcpDebugSessions()
    return r.message || '已停止全部调试会话'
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
  const current = document.documentElement.getAttribute('data-theme')
  if (current === 'light' || current === 'dark') {
    theme.value = current
  }
  await Promise.all([
    refreshStatus(),
    refreshGpu(),
    refreshClients(),
    refreshApps(),
    refreshPlugins(),
    refreshMcp(),
  ])
  pollTimer = window.setInterval(() => {
    refreshStatus()
    if (activeTab.value === 'pairing') refreshClients()
    if (activeTab.value === 'apps') refreshApps()
    if (activeTab.value === 'plugins') refreshPlugins()
    if (activeTab.value === 'mcp') refreshMcp()
  }, 1000)
})

onUnmounted(() => {
  if (pollTimer) window.clearInterval(pollTimer)
  if (toastTimer) window.clearTimeout(toastTimer)
})
</script>

<template>
  <div class="app-shell">
    <aside class="sidebar glass-chrome">
      <div class="brand">
        <div class="brand-title">
          <span class="brand-dot"></span>
          <span>Waydeck</span>
        </div>
        <div class="brand-sub">零拷贝串流控制台</div>
      </div>

      <nav class="nav-list">
        <button class="nav-btn" :class="{ active: activeTab === 'overview' }" @click="activeTab = 'overview'">
          <span>总览与控制</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'gpu' }" @click="activeTab = 'gpu'; refreshGpu()">
          <span>GPU 与编码器</span>
          <span v-if="status?.active_gpu" class="nav-meta mono">
            {{ status.active_gpu.vendor.toUpperCase() }}
          </span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'pairing' }" @click="activeTab = 'pairing'; refreshClients()">
          <span>配对管理</span>
          <span v-if="status?.pending_pin" class="nav-alert">
            <i class="status-dot warn"></i>PIN
          </span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'tuning' }" @click="activeTab = 'tuning'">
          <span>策略与调参</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'apps' }" @click="activeTab = 'apps'; refreshApps()">
          <span>应用管理</span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'plugins' }" @click="activeTab = 'plugins'; refreshPlugins(); refreshRegistry()">
          <span>插件管理</span>
          <span v-if="plugins.length > 0" class="nav-meta mono">
            {{ plugins.length }}
          </span>
        </button>
        <button class="nav-btn" :class="{ active: activeTab === 'mcp' }" @click="activeTab = 'mcp'; refreshMcp()">
          <span>MCP 配置</span>
          <span
            v-if="mcpStatus"
            class="status-dot"
            :class="mcpStatus.enabled ? 'ok' : 'off'"
            :title="mcpStatus.enabled ? 'MCP 已启用' : 'MCP 已禁用'"
          ></span>
        </button>
      </nav>

      <div class="sidebar-footer">
        <div class="mono">{{ status?.hostname || 'Waydeck Host' }}</div>
        <div>已配对 {{ status?.paired_count ?? 0 }} 台设备</div>
      </div>
    </aside>

    <div class="main-area">
      <header class="signal-bar glass-chrome">
        <div class="signal-left">
          <span v-if="status?.active_session" class="status-indicator live">
            <i class="status-dot"></i>推流中
          </span>
          <span v-else-if="status?.pending_pin" class="status-indicator pending">
            <i class="status-dot"></i>等待输入 PIN
          </span>
          <span v-else class="status-indicator off">
            <i class="status-dot"></i>空闲待机
          </span>

          <span v-if="status" class="signal-meta mono">
            <span>{{ status.fps.toFixed(1) }} FPS</span>
            <span class="signal-sep"></span>
            <span>编码 {{ status.encode_us }} µs</span>
            <span class="signal-sep"></span>
            <span>{{ (status.bitrate_kbps / 1000).toFixed(1) }} Mbps</span>
          </span>
          <span v-else-if="offlineErr" class="signal-meta" style="color: var(--danger)">
            {{ offlineErr }}
          </span>
        </div>

        <div class="signal-actions">
          <button
            v-if="status?.pending_pin && activeTab !== 'pairing'"
            class="btn btn-sm"
            @click="activeTab = 'pairing'"
          >
            前往输入 PIN
          </button>
          <button
            v-if="status?.active_session"
            class="btn btn-sm btn-ghost"
            :disabled="busy"
            @click="onForceIdr"
          >
            强制 IDR
          </button>
          <button
            type="button"
            class="btn btn-sm btn-ghost"
            :aria-label="theme === 'dark' ? '切换到浅色主题' : '切换到深色主题'"
            :title="theme === 'dark' ? '切换到浅色主题' : '切换到深色主题'"
            style="padding: 5px 8px"
            @click="toggleTheme"
          >
            <svg v-if="theme === 'dark'" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <circle cx="12" cy="12" r="4" />
              <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
            </svg>
            <svg v-else width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z" />
            </svg>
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
            @change-strategy="onChangeStrategy"
            @change-resolution="onChangeResolution"
          />
          <GpuTab
            v-else-if="activeTab === 'gpu'"
            :gpu="gpuInfo"
            :busy="busy"
            @save="onSaveGpu"
            @refresh="refreshGpu"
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
            :active-session="status.active_session"
            :live-bitrate-kbps="status.bitrate_kbps"
            :active-fec-pct="status.active_fec_pct"
            :has-active-session="Boolean(status.active_session)"
            :busy="busy"
            @save="onSaveTuning"
          />
          <AppsTab
            v-else-if="activeTab === 'apps'"
            :apps="apps"
            :config-path="appsConfigPath"
            :active-app-id="activeAppId"
            :mode="status.mode"
            :busy="busy"
            @launch="onLaunchApp"
            @stop="onStopApp"
            @refresh="refreshApps"
            @save="onSaveApp"
            @delete="onDeleteApp"
          />
          <PluginsTab
            v-else-if="activeTab === 'plugins'"
            :plugins="plugins"
            :registry-plugins="registryPlugins"
            :registry-url="registryUrl"
            :registry-loading="registryLoading"
            :registry-error="registryError"
            :search-paths="pluginSearchPaths"
            :active-plugin-id="activePluginId"
            :mode="status.mode"
            :busy="busy"
            @launch="onLaunchPlugin"
            @stop="onStopPlugin"
            @reload="onReloadPlugins"
            @refresh-registry="refreshRegistry"
            @install="onInstallPlugin"
            @uninstall="onUninstallPlugin"
          />
          <McpTab
            v-else
            ref="mcpTabRef"
            :mcp="mcpStatus"
            :gpu="gpuInfo"
            :busy="busy"
            @save="onSaveMcp"
            @refresh="refreshMcp"
            @test="onTestMcp"
            @stop-debug-session="onStopDebugSession"
            @stop-all-debug-sessions="onStopAllDebugSessions"
            @notify="showToast"
          />
        </template>
        <div v-else class="panel empty-state">
          {{ offlineErr ? `连接失败：${offlineErr}` : '正在连接 Waydeck 服务端…' }}
        </div>
      </main>
    </div>

    <div v-if="toast" class="toast glass-chrome" :class="toast.kind">
      {{ toast.msg }}
    </div>
  </div>
</template>
