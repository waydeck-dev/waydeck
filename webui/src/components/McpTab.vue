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
  const kind = d.is_discrete ? '独立显卡' : '集成显卡'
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
    '# Claude Code (Streamable HTTP 接入)',
    `claude mcp add --transport http waydeck ${mcpEndpointUrl.value}${authFlag}`,
    '',
    '# Codex CLI (Stdio 代理接入)',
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
      <h1 class="page-title">MCP 服务与接入配置</h1>
      <p class="page-desc">
        配置内置 Streamable HTTP MCP 端点、Bearer Token 鉴权与隔离 Wayland 调试引擎，并生成各类 AI 客户端接入配置。
      </p>
    </div>
    <div style="display: flex; gap: 8px">
      <button class="btn" :disabled="busy || !mcp?.enabled" @click="emit('test')">测试连通性</button>
      <button class="btn" :disabled="busy" @click="emit('refresh')">刷新</button>
    </div>
  </div>

  <div v-if="lastTestResult" class="pin-banner" style="border-color: rgba(52, 211, 153, 0.35); background: rgba(52, 211, 153, 0.08)">
    <div>
      <div style="font-weight: 600; color: var(--ok)">{{ lastTestResult.message }}</div>
      <div class="mono" style="font-size: 12px; color: var(--text-secondary); margin-top: 2px">
        协议版本 {{ lastTestResult.protocol_version }} · 延迟 {{ lastTestResult.latency_ms }} ms ·
        {{ lastTestResult.server_info?.name || 'waydeck-server' }} {{ lastTestResult.server_info?.version || '' }}
      </div>
    </div>
    <button class="btn btn-sm" @click="lastTestResult = null">关闭</button>
  </div>

  <div v-if="mcp" class="metric-grid">
    <div class="metric-box">
      <div class="metric-label">MCP 端点状态</div>
      <div class="metric-value" :style="{ color: mcp.enabled ? 'var(--ok)' : 'var(--danger)' }">
        {{ mcp.enabled ? '已启用' : '已禁用' }}
      </div>
      <div class="metric-unit mono">/mcp</div>
    </div>
    <div class="metric-box">
      <div class="metric-label">鉴权模式</div>
      <div class="metric-value" :style="{ color: mcp.auth_enabled ? 'var(--accent)' : 'var(--warn)' }">
        {{ mcp.auth_enabled ? 'Bearer Token' : '无鉴权开放' }}
      </div>
      <div class="metric-unit">{{ mcp.auth_enabled ? '已开启令牌校验' : '仅建议本机回环使用' }}</div>
    </div>
    <div class="metric-box">
      <div class="metric-label">活动会话</div>
      <div class="metric-value mono">{{ mcp.active_mcp_sessions }} / {{ mcp.debug_sessions.length }}</div>
      <div class="metric-unit">MCP HTTP / 隔离调试</div>
    </div>
    <div class="metric-box">
      <div class="metric-label">协议与工具</div>
      <div class="metric-value mono">{{ mcp.tool_count }}</div>
      <div class="metric-unit mono">MCP {{ mcp.protocol_version }}</div>
    </div>
  </div>

  <!-- Section 1: Server Configuration -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">服务端配置</h2>
      <span v-if="mcp" class="field-hint mono">{{ mcp.config_path }}</span>
    </div>

    <div class="form-grid">
      <div class="field">
        <label>Streamable HTTP 端点 (/mcp)</label>
        <label class="checkbox-row">
          <input v-model="enabled" type="checkbox" @change="markDirty" />
          <span>启用内置 MCP HTTP 服务（关闭后 `/mcp` 返回 404，不影响 WebUI 与 Stdio 独立模式）</span>
        </label>
      </div>

      <div class="field">
        <label>Bearer Token 鉴权（可选，留空则不校验）</label>
        <div style="display: flex; gap: 8px; flex-wrap: wrap">
          <input
            v-model="authToken"
            class="input-text mono"
            style="flex: 1; min-width: 220px"
            :type="showToken ? 'text' : 'password'"
            placeholder="留空表示无鉴权；或输入 / 随机生成 Bearer Token"
            autocomplete="off"
            @input="markDirty"
          />
          <button class="btn btn-sm" type="button" @click="showToken = !showToken">
            {{ showToken ? '隐藏' : '显示' }}
          </button>
          <button class="btn btn-sm" type="button" @click="generateToken">随机生成</button>
          <button class="btn btn-sm btn-danger" type="button" :disabled="!authToken" @click="clearToken">
            清空
          </button>
        </div>
        <span class="field-hint">保存后立即生效，并持久化至 mcp.toml；若局域网暴露强烈建议设置 Token。</span>
      </div>

      <div class="field-row">
        <div class="field">
          <label>隔离调试 GPU（从枚举结果选择）</label>
          <select
            v-if="enumeratedGpuDevices.length > 0"
            v-model="selectedDebugGpuKey"
            class="input-text"
          >
            <option v-if="selectedDebugGpuKey === '__custom__'" value="__custom__" disabled>
              当前配置（未匹配当前枚举）：{{ drmDevice }}
            </option>
            <option v-if="!selectedDebugGpuKey" value="" disabled>请选择显卡</option>
            <option v-for="d in enumeratedGpuDevices" :key="d.id" :value="d.drm_node!">
              {{ gpuOptionLabel(d) }}
            </option>
          </select>
          <div v-else class="field-hint" style="color: var(--warn)">
            暂未枚举到可用 GPU，请点击上方“刷新”或到 GPU 与编码器页面重新探测。
          </div>
          <span class="field-hint mono">
            {{
              drmDevice
                ? `DRM: ${drmDevice}${vulkanDeviceIndex !== '' ? ` · Vulkan #${vulkanDeviceIndex}` : ''}`
                : '选择显卡后自动同步 DRM 节点与 Vulkan 物理设备索引。'
            }}
          </span>
        </div>
      </div>

      <div class="field">
        <label class="checkbox-row">
          <input v-model="defaultEnableXwayland" type="checkbox" @change="markDirty" />
          <span>隔离调试会话默认启用 XWayland（支持 Steam / Wine / X11 游戏与启动器）</span>
        </label>
      </div>

      <div style="display: flex; gap: 10px; align-items: center; margin-top: 4px">
        <button class="btn btn-primary" :disabled="busy" @click="onSave">
          保存并热应用
        </button>
        <button class="btn" :disabled="busy || !dirty" @click="onReset">重置未保存修改</button>
        <span v-if="dirty" class="field-hint" style="color: var(--warn)">有未保存的修改</span>
      </div>
    </div>
  </section>

  <!-- Section 2: Client Integration Config -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">客户端接入配置</h2>
      <div style="display: flex; gap: 8px; align-items: center; flex-wrap: wrap">
        <button
          class="btn btn-sm"
          :class="{ 'btn-primary': hostMode === 'local' }"
          @click="hostMode = 'local'"
        >
          本机 127.0.0.1
        </button>
        <button
          class="btn btn-sm"
          :class="{ 'btn-primary': hostMode === 'current' }"
          @click="hostMode = 'current'"
        >
          当前访问地址 ({{ browserHost }})
        </button>
        <button
          class="btn btn-sm"
          :class="{ 'btn-primary': hostMode === 'custom' }"
          @click="hostMode = 'custom'"
        >
          自定义主机
        </button>
      </div>
    </div>

    <div v-if="hostMode === 'custom'" class="field" style="margin-bottom: 14px">
      <label>自定义主机名或局域网 IP</label>
      <input
        v-model="customHost"
        class="input-text mono"
        type="text"
        placeholder="例如 192.168.1.100 或 hostname.local"
      />
    </div>

    <div class="mcp-endpoint-bar">
      <div class="mcp-endpoint-item">
        <span class="metric-label">Streamable HTTP Endpoint</span>
        <code class="mono">{{ mcpEndpointUrl }}</code>
      </div>
      <div style="display: flex; gap: 8px; align-items: center">
        <label class="checkbox-row" style="font-size: 12px; color: var(--text-secondary)">
          <input v-model="useFullExePath" type="checkbox" />
          <span>Stdio 使用绝对路径</span>
        </label>
        <button class="btn btn-sm" @click="copyText(mcpEndpointUrl, ' MCP URL')">复制 URL</button>
      </div>
    </div>

    <div class="mcp-client-tabs">
      <button
        class="btn btn-sm"
        :class="{ 'btn-primary': clientTab === 'http-json' }"
        @click="clientTab = 'http-json'"
      >
        Streamable HTTP (Antigravity / Cursor / VS Code)
      </button>
      <button
        class="btn btn-sm"
        :class="{ 'btn-primary': clientTab === 'stdio-json' }"
        @click="clientTab = 'stdio-json'"
      >
        Stdio 代理 (Claude Desktop)
      </button>
      <button
        class="btn btn-sm"
        :class="{ 'btn-primary': clientTab === 'cli' }"
        @click="clientTab = 'cli'"
      >
        Claude Code / Codex CLI
      </button>
      <button
        class="btn btn-sm"
        :class="{ 'btn-primary': clientTab === 'curl' }"
        @click="clientTab = 'curl'"
      >
        cURL 联调
      </button>
    </div>

    <div class="code-panel">
      <div class="code-panel-head">
        <span class="field-hint">
          <template v-if="clientTab === 'http-json'">
            粘贴到客户端的 <code class="mono">mcpServers</code> 配置中（如 <code class="mono">mcp_config.json</code> / <code class="mono">.cursor/mcp.json</code>）
          </template>
          <template v-else-if="clientTab === 'stdio-json'">
            粘贴到 <code class="mono">claude_desktop_config.json</code>，通过 <code class="mono">waydeck-server mcp</code> 自动代理到当前运行实例
          </template>
          <template v-else-if="clientTab === 'cli'">
            在终端直接执行以下命令注册 Waydeck MCP
          </template>
          <template v-else>
            使用 cURL 验证 <code class="mono">/mcp</code> Streamable HTTP 握手与工具列表
          </template>
        </span>
        <button class="btn btn-sm btn-primary" @click="copyText(currentSnippet, '接入配置')">
          复制配置
        </button>
      </div>
      <pre class="code-block mono"><code>{{ currentSnippet }}</code></pre>
    </div>

    <div v-if="dirty" class="field-hint" style="color: var(--warn); margin-top: 8px">
      提示：当前表单有未保存的 Token 修改，上方接入配置基于服务端已生效配置生成；请先点击“保存并热应用”。
    </div>
  </section>

  <!-- Section 3: Active Debug Sessions -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">活动隔离调试会话 ({{ mcp?.debug_sessions.length ?? 0 }})</h2>
      <button
        v-if="mcp && mcp.debug_sessions.length > 0"
        class="btn btn-sm btn-danger"
        :disabled="busy"
        @click="emit('stopAllDebugSessions')"
      >
        停止全部会话
      </button>
    </div>

    <table v-if="mcp && mcp.debug_sessions.length > 0" class="data-table">
      <thead>
        <tr>
          <th>会话 ID</th>
          <th>目标应用</th>
          <th>Wayland / X11</th>
          <th>状态 / TTL</th>
          <th style="width: 90px">操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="s in mcp.debug_sessions" :key="s.session_id">
          <td class="mono">{{ s.session_id }}</td>
          <td>
            <div>{{ s.target_title }}</div>
            <div class="mono" style="font-size: 11px; color: var(--text-secondary)">{{ s.target_id }}</div>
          </td>
          <td class="mono" style="font-size: 12px">
            <div>{{ s.wayland_display }}</div>
            <div v-if="s.x11_display" style="color: var(--text-secondary)">{{ s.x11_display }}</div>
          </td>
          <td class="mono" style="font-size: 12px">
            <span :style="{ color: s.process_alive ? 'var(--ok)' : 'var(--text-secondary)' }">
              {{ s.process_alive ? '运行中' : '已退出' }}
            </span>
            · {{ s.age_secs }}s / {{ s.ttl_secs }}s
          </td>
          <td>
            <button
              class="btn btn-sm btn-danger"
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
      当前没有运行中的隔离 Wayland 调试会话（通过 MCP <code class="mono">start_debug_session</code> 启动后会显示在此处）。
    </div>
  </section>

  <!-- Section 4: Exposed MCP Tools -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">已暴露 MCP 工具 ({{ filteredTools.length }})</h2>
      <div style="display: flex; gap: 6px; flex-wrap: wrap">
        <button
          v-for="cat in [
            { id: 'all', label: '全部' },
            { id: 'stream', label: '串流控制' },
            { id: 'apps', label: '应用管理' },
            { id: 'plugins', label: '插件管理' },
            { id: 'debug', label: '隔离调试' },
          ]"
          :key="cat.id"
          class="btn btn-sm"
          :class="{ 'btn-primary': toolFilter === cat.id }"
          @click="toolFilter = cat.id as typeof toolFilter"
        >
          {{ cat.label }}
        </button>
      </div>
    </div>

    <div class="mcp-tool-list">
      <div v-for="t in filteredTools" :key="t.name" class="mcp-tool-item">
        <div class="mcp-tool-head">
          <code class="mono mcp-tool-name">{{ t.name }}</code>
          <span class="dep-chip ok">{{ categoryLabel(t.category) }}</span>
        </div>
        <div class="mcp-tool-desc">{{ t.description }}</div>
      </div>
    </div>
  </section>
</template>
