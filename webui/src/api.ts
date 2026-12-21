export interface TelemetryPoint {
  ts_ms: number
  fps: number
  compute_us: number
  encode_us: number
  bitrate_kbps: number
}

export interface ActiveSessionInfo {
  session_id: number
  client_name: string
  peer: string
  width: number
  height: number
  negotiated_width: number
  negotiated_height: number
  fps_num: number
  fps_den: number
  codec: string
  bitrate_kbps: number
}

export interface PendingPinInfo {
  unique_id: string
  client_name: string
  age_secs: number
}

export interface MoonlightPortsInfo {
  http: number
  https: number
  rtsp: number
  video: number
  control: number
  audio: number
  web: number
}

export type RateControlStrategy = 'fixed' | 'quality' | 'balanced' | 'smooth'
export type ResolutionPreset = 'native' | '1080p' | '860p' | '720p'

export function computeScaledResolution(
  negotiatedW: number,
  negotiatedH: number,
  preset: ResolutionPreset,
): { width: number; height: number } {
  const w = Math.max(64, Math.round(negotiatedW))
  const h = Math.max(64, Math.round(negotiatedH))
  const target =
    preset === '1080p' ? 1080 : preset === '860p' ? 860 : preset === '720p' ? 720 : null
  if (target === null) return { width: w, height: h }
  const shortEdge = Math.min(w, h)
  if (shortEdge <= target) return { width: w, height: h }
  const scale = target / shortEdge
  const align4 = (v: number) => Math.max(64, Math.round(v / 4) * 4)
  return w >= h
    ? { width: align4(w * scale), height: align4(target) }
    : { width: align4(target), height: align4(h * scale) }
}

export interface TuningConfig {
  bitrate_kbps: number
  max_bitrate_kbps: number
  rate_control_strategy: RateControlStrategy
  resolution_preset: ResolutionPreset
  pacing_fraction: number
  max_pacing_us: number
  fec_percentage: number
  min_required_fec_packets: number
  default_width: number
  default_height: number
  default_fps: number
  force_fixed_pacing: boolean
  macos_keymap: boolean
}

export interface AppEntryInfo {
  id: string
  title: string
  category: string
  description: string
  cover: string | null
  command: string
  args: string[]
  isolated_dbus: boolean
  available: boolean
  running: boolean
}

export interface UpsertAppPayload {
  id: string
  title: string
  category: string
  description: string
  cover: string | null
  command: string
  args: string[]
  isolated_dbus: boolean
}

export interface PluginEntryInfo {
  id: string
  name: string
  version: string
  kind: 'desktop' | 'session' | 'tool' | string
  category: string
  description: string
  entrypoint: string
  dir: string
  requires: string[]
  missing_requires: string[]
  entrypoint_executable: boolean
  available: boolean
  running: boolean
  user_installed: boolean
  source_url: string | null
  is_official: boolean
  author: string | null
  homepage: string | null
}

export interface RegistryPluginInfo {
  id: string
  name: string
  version: string
  kind: 'desktop' | 'session' | 'tool' | string
  category: string
  description: string
  requires: string[]
  install_url: string
  author: string | null
  homepage: string | null
  installed: boolean
  installed_version: string | null
  update_available: boolean
}

export interface PluginRegistryResponse {
  ok: boolean
  registry_url: string
  updated_at: string | null
  plugins: RegistryPluginInfo[]
}

export interface PluginsResponse {
  active_plugin_id: string | null
  search_paths: string[]
  plugins: PluginEntryInfo[]
}

export interface PairedClientInfo {
  unique_id: string
  fingerprint: string
}

export interface McpToolInfo {
  name: string
  category: 'stream' | 'apps' | 'plugins' | 'debug' | string
  description: string
}

export interface McpDebugEngineConfig {
  drm_device: string
  vulkan_device_index: number | null
  default_enable_xwayland: boolean
}

export interface McpDebugSessionInfo {
  session_id: string
  target_id: string
  target_title: string
  wayland_display: string
  x11_display: string | null
  process_alive: boolean
  age_secs: number
  ttl_secs: number
}

export interface McpStatusResponse {
  ok: boolean
  enabled: boolean
  auth_enabled: boolean
  auth_token: string | null
  config_path: string
  protocol_version: string
  web_port: number
  executable_path: string
  active_mcp_sessions: number
  tool_count: number
  tools: McpToolInfo[]
  debug_engine: McpDebugEngineConfig
  debug_sessions: McpDebugSessionInfo[]
  message?: string
}

export interface McpConfigPatch {
  enabled?: boolean
  auth_token?: string
  clear_auth_token?: boolean
  drm_device?: string
  vulkan_device_index?: number | null
  default_enable_xwayland?: boolean
}

export interface McpTestResponse {
  ok: boolean
  latency_ms: number
  protocol_version: string
  tool_count: number
  server_info: { name?: string; version?: string }
  message: string
}

export interface ActiveGpuInfo {
  device_id: string
  device_name: string
  vendor: string
  backend: string
  backend_label: string
  drm_device: string | null
  vulkan_device_index: number | null
  encoder_name: string
  adapter_notes: string
  single_gpu_pipeline?: boolean
}

export interface CodecCapability {
  codec: string
  encode: boolean
}

export interface BackendCapability {
  backend: string
  label: string
  available: boolean
  implemented: boolean
  usable: boolean
  codecs: CodecCapability[]
  features: string[]
  notes: string
}

export interface GpuDeviceInfo {
  id: string
  name: string
  vendor: string
  vendor_id: number
  device_id: number
  pci_bus: string | null
  pci_driver: string | null
  drm_node: string | null
  vulkan_device_index: number | null
  vulkan_driver: string | null
  is_discrete: boolean
  adapter_notes: string
  backends: BackendCapability[]
  pipeline_ready?: boolean
}

export interface GpuConfigInfo {
  device: string
  backend: string
}

export interface GpuBackendSummary {
  backend: string
  label: string
  implemented: boolean
}

export interface GpuStatusResponse {
  ok: boolean
  config_path: string
  config: GpuConfigInfo
  config_device_id: string | null
  pending_restart: boolean
  active: ActiveGpuInfo | null
  single_gpu_pipeline?: boolean
  pipeline_policy?: string
  devices: GpuDeviceInfo[]
  backends: GpuBackendSummary[]
  message?: string
}

export interface GpuConfigPatch {
  device?: string
  backend?: string
}

export interface ServerStatusResponse {
  hostname: string
  mode: string
  transport: string
  gpu_name: string
  encoder_name: string
  active_gpu: ActiveGpuInfo | null
  wayland_display: string | null
  unique_id: string | null
  ports: MoonlightPortsInfo | null
  active_session: ActiveSessionInfo | null
  active_app_id: string | null
  pending_pin: PendingPinInfo | null
  paired_count: number
  frames_sent: number
  idr_count: number
  fps: number
  compute_us: number
  encode_us: number
  bitrate_kbps: number
  fec_m: number
  active_fec_pct: number
  config: TuningConfig
  history: TelemetryPoint[]
}

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    headers: { 'Content-Type': 'application/json', ...(init?.headers ?? {}) },
    ...init,
  })
  const text = await res.text()
  if (!res.ok) {
    let msg = text || `${res.status} ${res.statusText}`
    try {
      const parsed = JSON.parse(text)
      if (parsed?.error) msg = parsed.error
    } catch {
      // plain text error
    }
    throw new Error(msg)
  }
  return text ? (JSON.parse(text) as T) : ({} as T)
}

export const api = {
  getStatus: () => requestJson<ServerStatusResponse>('/api/status'),
  submitPin: (pin: string) =>
    requestJson<{ ok: boolean; message: string }>('/api/pin', {
      method: 'POST',
      body: JSON.stringify({ pin }),
    }),
  getClients: () => requestJson<{ clients: PairedClientInfo[] }>('/api/clients'),
  unpairClient: (uniqueId: string) =>
    requestJson<{ ok: boolean }>(`/api/clients/${encodeURIComponent(uniqueId)}`, {
      method: 'DELETE',
    }),
  updateConfig: (patch: Partial<TuningConfig>) =>
    requestJson<{ ok: boolean; config: TuningConfig; message: string }>('/api/config', {
      method: 'POST',
      body: JSON.stringify(patch),
    }),
  getGpu: () => requestJson<GpuStatusResponse>('/api/gpu'),
  updateGpuConfig: (patch: GpuConfigPatch) =>
    requestJson<GpuStatusResponse>('/api/gpu', {
      method: 'POST',
      body: JSON.stringify(patch),
    }),
  getApps: () =>
    requestJson<{ active_app_id: string | null; config_path?: string; apps: AppEntryInfo[] }>('/api/apps'),
  saveApp: (payload: UpsertAppPayload) =>
    requestJson<{ ok: boolean; message: string }>('/api/apps', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteApp: (appId: string) =>
    requestJson<{ ok: boolean; message: string }>(`/api/apps/${encodeURIComponent(appId)}`, {
      method: 'DELETE',
    }),
  launchApp: (appId: string) =>
    requestJson<{ ok: boolean; message: string }>('/api/apps/launch', {
      method: 'POST',
      body: JSON.stringify({ app_id: appId }),
    }),
  stopApp: () =>
    requestJson<{ ok: boolean; message: string }>('/api/apps/stop', {
      method: 'POST',
    }),
  getPlugins: () => requestJson<PluginsResponse>('/api/plugins'),
  launchPlugin: (pluginId: string) =>
    requestJson<{ ok: boolean; message: string }>('/api/plugins/launch', {
      method: 'POST',
      body: JSON.stringify({ plugin_id: pluginId }),
    }),
  stopPlugin: () =>
    requestJson<{ ok: boolean; message: string }>('/api/plugins/stop', {
      method: 'POST',
    }),
  reloadPlugins: () =>
    requestJson<{ ok: boolean; count: number; message: string }>('/api/plugins/reload', {
      method: 'POST',
    }),
  getPluginRegistry: () => requestJson<PluginRegistryResponse>('/api/plugins/registry'),
  installPlugin: (payload: { url: string; id?: string; official?: boolean }) =>
    requestJson<{ ok: boolean; id: string; version: string; message: string }>('/api/plugins/install', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  uninstallPlugin: (pluginId: string) =>
    requestJson<{ ok: boolean; message: string }>(`/api/plugins/${encodeURIComponent(pluginId)}`, {
      method: 'DELETE',
    }),
  forceIdr: () =>
    requestJson<{ ok: boolean; message: string }>('/api/control/idr', {
      method: 'POST',
    }),
  stopSession: () =>
    requestJson<{ ok: boolean; message: string }>('/api/control/stop-session', {
      method: 'POST',
    }),
  getMcp: () => requestJson<McpStatusResponse>('/api/mcp'),
  updateMcpConfig: (patch: McpConfigPatch) =>
    requestJson<McpStatusResponse>('/api/mcp/config', {
      method: 'POST',
      body: JSON.stringify(patch),
    }),
  testMcp: () =>
    requestJson<McpTestResponse>('/api/mcp/test', {
      method: 'POST',
      body: '{}',
    }),
  stopMcpDebugSession: (sessionId: string) =>
    requestJson<{ ok: boolean; message: string }>(
      `/api/mcp/debug-sessions/${encodeURIComponent(sessionId)}`,
      { method: 'DELETE' },
    ),
  stopAllMcpDebugSessions: () =>
    requestJson<{ ok: boolean; stopped: number; message: string }>(
      '/api/mcp/debug-sessions/stop-all',
      { method: 'POST' },
    ),
  getClipboard: (target: 'auto' | 'host' | 'kde' = 'auto') =>
    requestJson<{ ok: boolean; target: string; wayland_display: string; text: string }>(
      `/api/clipboard?target=${encodeURIComponent(target)}`,
    ),
  setClipboard: (text: string, target: 'auto' | 'host' | 'kde' = 'auto') =>
    requestJson<{ ok: boolean; target: string; wayland_display: string; bytes: number; message: string }>(
      '/api/clipboard',
      {
        method: 'POST',
        body: JSON.stringify({ text, target }),
      },
    ),
}
