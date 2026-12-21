<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import type {
  GpuDeviceInfo,
  GpuStatusResponse,
  McpConfigPatch,
  McpStatusResponse,
  McpTestResponse,
} from '../api'

const props = defineProps<{
  mcp: McpStatusResponse | null
  gpu: GpuStatusResponse | null
  busy: boolean
}>()

const emit = defineEmits<{
  save: [patch: McpConfigPatch]
  refresh: []
  test: []
  stopDebugSession: [sessionId: string]
  stopAllDebugSessions: []
  notify: [msg: string, kind?: 'ok' | 'err']
}>()

const enabled = ref(true)
const authToken = ref('')
const showToken = ref(false)
const drmDevice = ref('')
const vulkanDeviceIndex = ref('')
const defaultEnableXwayland = ref(true)
const dirty = ref(false)

const enumeratedGpuDevices = computed<GpuDeviceInfo[]>(() =>
  (props.gpu?.devices ?? []).filter((d) => d.drm_node && d.pipeline_ready !== false),
)

const gpuOptionLabel = (d: GpuDeviceInfo) => {
  const kind = d.is_discrete ? '独显' : '集显'
  const vk = d.vulkan_device_index === null ? '' : ` · Vulkan #${d.vulkan_device_index}`
  return `${d.name} (${kind}) · ${d.drm_node}${vk}`
}

const selectedDebugGpuKey = computed({
  get() {
    const match = enumeratedGpuDevices.value.find((d) => d.drm_node === drmDevice.value.trim())
    if (match?.drm_node) return match.drm_node
    return drmDevice.value.trim() ? '__custom__' : ''
  },
  set(val: string) {
    if (!val || val === '__custom__') return
    const match = enumeratedGpuDevices.value.find((d) => d.drm_node === val)
    if (!match || !match.drm_node) return
    drmDevice.value = match.drm_node
    vulkanDeviceIndex.value =
      match.vulkan_device_index === null ? '' : String(match.vulkan_device_index)
    markDirty()
  },
})

type ClientKind = 'http-json' | 'stdio-json' | 'cli' | 'curl'
const clientTab = ref<ClientKind>('http-json')
const hostMode = ref<'local' | 'current' | 'custom'>('local')
const customHost = ref('')
const useFullExePath = ref(false)
const toolFilter = ref<'all' | 'stream' | 'apps' | 'plugins' | 'debug'>('all')
const lastTestResult = ref<McpTestResponse | null>(null)

const syncFromProps = (m: McpStatusResponse) => {
  enabled.value = m.enabled
  authToken.value = m.auth_token ?? ''
  drmDevice.value = m.debug_engine.drm_device
  vulkanDeviceIndex.value =
    m.debug_engine.vulkan_device_index === null || m.debug_engine.vulkan_device_index === undefined
      ? ''
      : String(m.debug_engine.vulkan_device_index)
  defaultEnableXwayland.value = m.debug_engine.default_enable_xwayland
  dirty.value = false
}

watch(
  () => props.mcp,
  (m) => {
    if (m && !dirty.value) {
      syncFromProps(m)
    }
  },
  { immediate: true },
)

const markDirty = () => {
  dirty.value = true
}

const generateToken = () => {
  const bytes = new Uint8Array(24)
  crypto.getRandomValues(bytes)
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
  authToken.value = `wd_mcp_${hex}`
  showToken.value = true
  dirty.value = true
}

const clearToken = () => {
  authToken.value = ''
  dirty.value = true
}

const onSave = () => {
  const trimmedToken = authToken.value.trim()
  const vkRaw = vulkanDeviceIndex.value.trim()
  let parsedVk: number | null = null
  if (vkRaw !== '') {
    const n = Number(vkRaw)
    if (!Number.isInteger(n) || n < 0) {
      emit('notify', 'Vulkan 设备索引必须是非负整数或留空', 'err')
      return
    }
    parsedVk = n
  }
  const resolvedDrm = drmDevice.value.trim() || props.mcp?.debug_engine.drm_device || ''
  if (!resolvedDrm) {
    emit('notify', '请先从枚举列表中选择一块可用显卡', 'err')
    return
  }
  const patch: McpConfigPatch = {
    enabled: enabled.value,
    drm_device: resolvedDrm,
    vulkan_device_index: parsedVk,
    default_enable_xwayland: defaultEnableXwayland.value,
  }
  if (trimmedToken) {
    patch.auth_token = trimmedToken
  } else {
    patch.clear_auth_token = true
  }
  dirty.value = false
  emit('save', patch)
}

const onReset = () => {
  if (props.mcp) {
    syncFromProps(props.mcp)
  }
}

const browserHost = computed(() => window.location.hostname || '127.0.0.1')

const effectiveHost = computed(() => {
  if (hostMode.value === 'local') return '127.0.0.1'
  if (hostMode.value === 'current') return browserHost.value
  return customHost.value.trim() || browserHost.value
})

const effectivePort = computed(() => props.mcp?.web_port || Number(window.location.port) || 47990)

const baseUrl = computed(() => `http://${effectiveHost.value}:${effectivePort.value}`)
const mcpEndpointUrl = computed(() => `${baseUrl.value}/mcp`)
const activeToken = computed(() => props.mcp?.auth_token ?? '')
const commandBin = computed(() =>
  useFullExePath.value && props.mcp?.executable_path ? props.mcp.executable_path : 'waydeck-server',
)

const httpJsonSnippet = computed(() => {
  const serverObj: Record<string, unknown> = {
    type: 'streamable-http',
    url: mcpEndpointUrl.value,
  }
  if (activeToken.value) {
    serverObj.headers = {
      Authorization: `Bearer ${activeToken.value}`,
    }
  }
  return JSON.stringify({ mcpServers: { waydeck: serverObj } }, null, 2)
})

const stdioJsonSnippet = computed(() => {
  const args = ['mcp']
  if (effectiveHost.value !== '127.0.0.1' || effectivePort.value !== 47990) {
    args.push('--server-url', baseUrl.value)
  }
  const serverObj: Record<string, unknown> = {
    command: commandBin.value,
    args,
  }
  if (activeToken.value) {
    serverObj.env = {
      WAYDECK_MCP_TOKEN: activeToken.value,
    }
  }
  return JSON.stringify({ mcpServers: { waydeck: serverObj } }, null, 2)
})

const cliSnippet = computed(() => {
  const authFlag = activeToken.value ? ` \\\n  --header "Authorization: Bearer ${activeToken.value}"` : ''
  const urlFlag =
    effectiveHost.value !== '127.0.0.1' || effectivePort.value !== 47990
      ? ` --server-url ${baseUrl.value}`
      : ''
  const envPrefix = activeToken.value ? `WAYDECK_MCP_TOKEN="${activeToken.value}" ` : ''
  return [
    '# Claude Code (Streamable HTTP)',
    `claude mcp add --transport http waydeck ${mcpEndpointUrl.value}${authFlag}`,
    '',
    '# Codex CLI (Stdio 代理)',
    `${envPrefix}codex mcp add waydeck -- ${commandBin.value} mcp${urlFlag}`,
  ].join('\n')
})

const curlSnippet = computed(() => {
  const authHeader = activeToken.value ? ` \\\n  -H "Authorization: Bearer ${activeToken.value}"` : ''
  return [
    '# 1. Initialize MCP session',
    `curl -sS -i -X POST ${mcpEndpointUrl.value} \\`,
    `  -H "Content-Type: application/json"${authHeader} \\`,
    `  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"curl","version":"1.0"}}}'`,
    '',
    '# 2. List all available tools',
    `curl -sS -X POST ${mcpEndpointUrl.value} \\`,
    `  -H "Content-Type: application/json"${authHeader} \\`,
    `  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'`,
  ].join('\n')
})

const currentSnippet = computed(() => {
  switch (clientTab.value) {
    case 'http-json':
      return httpJsonSnippet.value
    case 'stdio-json':
      return stdioJsonSnippet.value
    case 'cli':
      return cliSnippet.value
    case 'curl':
      return curlSnippet.value
  }
})

const snippetHint = computed(() => {
  switch (clientTab.value) {
    case 'http-json':
      return 'mcp_config.json / .cursor/mcp.json'
    case 'stdio-json':
      return 'claude_desktop_config.json'
    case 'cli':
      return '终端注册命令'
    case 'curl':
      return '握手与工具列表联调'
  }
})

const copyText = async (text: string, label: string) => {
  try {
    await navigator.clipboard.writeText(text)
    emit('notify', `已复制${label}`, 'ok')
  } catch {
    emit('notify', `复制失败，请手动选中复制${label}`, 'err')
  }
}

const filteredTools = computed(() => {
  const list = props.mcp?.tools ?? []
  if (toolFilter.value === 'all') return list
  return list.filter((t) => t.category === toolFilter.value)
})

const categoryLabel = (cat: string) => {
  switch (cat) {
    case 'stream':
      return '串流控制'
    case 'apps':
      return '应用管理'
    case 'plugins':
      return '插件管理'
    case 'debug':
      return '隔离调试'
    default:
      return cat
  }
}

defineExpose({
  setTestResult: (res: McpTestResponse) => {
    lastTestResult.value = res
  },
})
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">MCP 配置</h1>
      <p class="page-desc">
        内置 Streamable HTTP MCP 端点、令牌鉴权与隔离调试引擎。
      </p>
    </div>
    <div class="page-actions">
      <button class="btn btn-ghost" :disabled="busy" @click="emit('refresh')">刷新</button>
      <button class="btn" :disabled="busy || !mcp?.enabled" @click="emit('test')">测试连通性</button>
    </div>
  </div>

  <div v-if="lastTestResult" class="notice-bar ok">
    <div>
      <strong style="color: var(--ok)">{{ lastTestResult.message }}</strong>
      <div class="notice-sub mono">
        协议 {{ lastTestResult.protocol_version }} · 延迟 {{ lastTestResult.latency_ms }} ms ·
        {{ lastTestResult.server_info?.name || 'waydeck-server' }} {{ lastTestResult.server_info?.version || '' }}
      </div>
    </div>
    <button class="btn btn-sm btn-ghost" @click="lastTestResult = null">关闭</button>
  </div>

  <div v-if="mcp" class="kpi-strip standalone">
    <div class="kpi-item">
      <div class="kpi-label">端点状态</div>
      <div class="kpi-value compact">
        <span class="inline-status" :class="mcp.enabled ? 'ok' : 'off'" style="font-size: 16px; font-weight: 600">
          <i class="status-dot" :class="mcp.enabled ? 'ok' : 'off'"></i>
          {{ mcp.enabled ? '已启用' : '已禁用' }}
        </span>
      </div>
    </div>
    <div class="kpi-item">
      <div class="kpi-label">鉴权模式</div>
      <div class="kpi-value compact">{{ mcp.auth_enabled ? 'Bearer Token' : '无鉴权开放' }}</div>
    </div>
    <div class="kpi-item">
      <div class="kpi-label">活动会话</div>
      <div class="kpi-value compact mono">
        {{ mcp.active_mcp_sessions }} / {{ mcp.debug_sessions.length }}
        <span class="kpi-unit">HTTP / 调试</span>
      </div>
    </div>
    <div class="kpi-item">
      <div class="kpi-label">暴露工具</div>
      <div class="kpi-value compact mono">
        {{ mcp.tool_count }}
        <span class="kpi-unit">{{ mcp.protocol_version }}</span>
      </div>
    </div>
  </div>

  <!-- Split View: Left Server Config / Right Client Snippets -->
  <div class="mcp-split">
    <!-- Left: Server Config -->
    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">服务端配置</h2>
        <span v-if="dirty" class="inline-status warn">
          <i class="status-dot warn"></i>未保存
        </span>
      </div>

      <div style="display: flex; flex-direction: column; gap: 20px">
        <div class="field">
          <label class="checkbox-row">
            <input v-model="enabled" type="checkbox" @change="markDirty" />
            <span>启用内置 MCP HTTP 服务 (<code class="mono">/mcp</code>)</span>
            <span
              class="hint-tip"
              tabindex="0"
              data-tip="关闭后 /mcp 返回 404，不影响 WebUI 与 Stdio 独立模式。"
            >?</span>
          </label>
        </div>

        <div class="field">
          <div class="field-row">
            <label>
              Bearer Token 鉴权
              <span
                class="hint-tip"
                tabindex="0"
                data-tip="留空则不校验令牌；局域网暴露时建议设置 Token。保存后写入 mcp.toml 并立即生效。"
              >?</span>
            </label>
            <div style="display: flex; gap: 4px">
              <button class="btn btn-sm btn-ghost" type="button" @click="showToken = !showToken">
                {{ showToken ? '隐藏' : '显示' }}
              </button>
              <button class="btn btn-sm btn-ghost" type="button" @click="generateToken">生成</button>
              <button class="btn btn-sm btn-danger-ghost" type="button" :disabled="!authToken" @click="clearToken">
                清空
              </button>
            </div>
          </div>
          <input
            v-model="authToken"
            class="input-text mono"
            :type="showToken ? 'text' : 'password'"
            placeholder="留空表示无鉴权"
            autocomplete="off"
            @input="markDirty"
          />
        </div>

        <div class="field">
          <label>隔离调试 GPU</label>
          <select
            v-if="enumeratedGpuDevices.length > 0"
            v-model="selectedDebugGpuKey"
            class="input-text"
          >
            <option v-if="selectedDebugGpuKey === '__custom__'" value="__custom__" disabled>
              当前配置（未匹配枚举）：{{ drmDevice }}
            </option>
            <option v-if="!selectedDebugGpuKey" value="" disabled>请选择显卡</option>
            <option v-for="d in enumeratedGpuDevices" :key="d.id" :value="d.drm_node!">
              {{ gpuOptionLabel(d) }}
            </option>
          </select>
          <div v-else class="field-hint" style="color: var(--warn)">
            暂未枚举到可用 GPU，请先刷新或到 GPU 与编码器页面探测。
          </div>
        </div>

        <div class="field">
          <label class="checkbox-row">
            <input v-model="defaultEnableXwayland" type="checkbox" @change="markDirty" />
            <span>默认启用 XWayland（支持 Steam / Wine / X11）</span>
          </label>
        </div>

        <div style="display: flex; gap: 8px; align-items: center; padding-top: 8px; border-top: 1px solid var(--border-subtle)">
          <button class="btn btn-primary" :disabled="busy" @click="onSave">保存并热应用</button>
          <button class="btn btn-ghost" :disabled="busy || !dirty" @click="onReset">重置</button>
        </div>
      </div>

      <details v-if="mcp" class="disclosure">
        <summary>配置文件路径与节点细节</summary>
        <div class="disclosure-body kv-rows">
          <div class="kv-row" style="grid-template-columns: 96px 1fr">
            <span class="kv-row-label">配置文件</span>
            <span class="kv-row-value mono">{{ mcp.config_path }}</span>
          </div>
          <div class="kv-row" style="grid-template-columns: 96px 1fr">
            <span class="kv-row-label">调试节点</span>
            <span class="kv-row-value mono">
              {{ drmDevice || '—' }}<template v-if="vulkanDeviceIndex !== ''"> · Vulkan #{{ vulkanDeviceIndex }}</template>
            </span>
          </div>
        </div>
      </details>
    </section>

    <!-- Right: Client Integration Config -->
    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">客户端接入配置</h2>
        <div class="segmented" role="group" aria-label="主机地址模式">
          <button type="button" class="seg-btn" :class="{ active: hostMode === 'local' }" @click="hostMode = 'local'">
            本机
          </button>
          <button type="button" class="seg-btn" :class="{ active: hostMode === 'current' }" @click="hostMode = 'current'">
            {{ browserHost }}
          </button>
          <button type="button" class="seg-btn" :class="{ active: hostMode === 'custom' }" @click="hostMode = 'custom'">
            自定义
          </button>
        </div>
      </div>

      <div v-if="hostMode === 'custom'" class="field" style="margin-bottom: 12px">
        <input
          v-model="customHost"
          class="input-text mono"
          type="text"
          placeholder="例如 192.168.1.100 或 hostname.local"
        />
      </div>

      <div class="mcp-endpoint-line">
        <code class="mono" style="font-size: 12.5px; color: var(--text-primary)">{{ mcpEndpointUrl }}</code>
        <div style="display: flex; align-items: center; gap: 8px">
          <label class="checkbox-row" style="font-size: 12px; color: var(--text-muted)">
            <input v-model="useFullExePath" type="checkbox" />
            <span>绝对路径</span>
          </label>
          <button class="btn btn-sm btn-ghost" @click="copyText(mcpEndpointUrl, ' MCP URL')">复制 URL</button>
        </div>
      </div>

      <div class="segmented" role="tablist" aria-label="客户端配置格式" style="width: 100%">
        <button type="button" class="seg-btn" :class="{ active: clientTab === 'http-json' }" @click="clientTab = 'http-json'">
          HTTP JSON
        </button>
        <button type="button" class="seg-btn" :class="{ active: clientTab === 'stdio-json' }" @click="clientTab = 'stdio-json'">
          Stdio 代理
        </button>
        <button type="button" class="seg-btn" :class="{ active: clientTab === 'cli' }" @click="clientTab = 'cli'">
          CLI 命令
        </button>
        <button type="button" class="seg-btn" :class="{ active: clientTab === 'curl' }" @click="clientTab = 'curl'">
          cURL
        </button>
      </div>

      <div class="code-panel">
        <div class="code-panel-head">
          <span class="field-hint mono">{{ snippetHint }}</span>
          <button class="btn btn-sm" @click="copyText(currentSnippet, '接入配置')">复制配置</button>
        </div>
        <pre class="code-block mono"><code>{{ currentSnippet }}</code></pre>
      </div>

      <div v-if="dirty" class="field-hint" style="color: var(--warn); margin-top: 8px">
        当前表单有未保存修改；上方代码基于已生效配置生成。
      </div>
    </section>
  </div>

  <!-- Active Debug Sessions -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">隔离调试会话 ({{ mcp?.debug_sessions.length ?? 0 }})</h2>
      <button
        v-if="mcp && mcp.debug_sessions.length > 0"
        class="btn btn-sm btn-danger-ghost"
        :disabled="busy"
        @click="emit('stopAllDebugSessions')"
      >
        停止全部
      </button>
    </div>

    <table v-if="mcp && mcp.debug_sessions.length > 0" class="data-table">
      <thead>
        <tr>
          <th>会话 ID</th>
          <th>目标应用</th>
          <th>Wayland / X11</th>
          <th>状态 / TTL</th>
          <th style="width: 80px">操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="s in mcp.debug_sessions" :key="s.session_id">
          <td class="mono">{{ s.session_id }}</td>
          <td>
            <div>{{ s.target_title }}</div>
            <div class="mono" style="font-size: 11px; color: var(--text-muted)">{{ s.target_id }}</div>
          </td>
          <td class="mono" style="font-size: 12px">
            <div>{{ s.wayland_display }}</div>
            <div v-if="s.x11_display" style="color: var(--text-muted)">{{ s.x11_display }}</div>
          </td>
          <td class="mono" style="font-size: 12px">
            <span class="inline-status" :class="s.process_alive ? 'ok' : 'off'">
              <i class="status-dot" :class="s.process_alive ? 'ok' : 'off'"></i>
              {{ s.process_alive ? '运行中' : '已退出' }}
            </span>
            <span style="color: var(--text-muted); margin-left: 8px">{{ s.age_secs }}s / {{ s.ttl_secs }}s</span>
          </td>
          <td>
            <button
              class="btn btn-sm btn-danger-ghost"
              :disabled="busy"
              @click="emit('stopDebugSession', s.session_id)"
            >
              停止
            </button>
          </td>
        </tr>
      </tbody>
    </table>
    <div v-else class="empty-state">
      暂无运行中的隔离 Wayland 调试会话。
    </div>

    <details class="disclosure">
      <summary>已暴露 MCP 工具 ({{ filteredTools.length }})</summary>
      <div class="disclosure-body">
        <div style="margin-bottom: 12px">
          <div class="segmented">
            <button
              v-for="cat in [
                { id: 'all', label: '全部' },
                { id: 'stream', label: '串流' },
                { id: 'apps', label: '应用' },
                { id: 'plugins', label: '插件' },
                { id: 'debug', label: '调试' },
              ]"
              :key="cat.id"
              type="button"
              class="seg-btn"
              :class="{ active: toolFilter === cat.id }"
              @click="toolFilter = cat.id as typeof toolFilter"
            >
              {{ cat.label }}
            </button>
          </div>
        </div>
        <div class="tool-rows">
          <div v-for="t in filteredTools" :key="t.name" class="tool-row">
            <code class="mono tool-name">{{ t.name }}</code>
            <span class="tool-cat">{{ categoryLabel(t.category) }}</span>
            <span class="tool-desc">{{ t.description }}</span>
          </div>
        </div>
      </div>
    </details>
  </section>
</template>
