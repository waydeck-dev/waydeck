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

export interface TuningConfig {
  bitrate_kbps: number
  max_bitrate_kbps: number
  pacing_fraction: number
  max_pacing_us: number
  fec_percentage: number
  min_required_fec_packets: number
  default_width: number
  default_height: number
  default_fps: number
  force_fixed_pacing: boolean
}

export interface AppEntryInfo {
  id: string
  title: string
  category: string
  command: string
  available: boolean
  running: boolean
}

export interface PairedClientInfo {
  unique_id: string
  fingerprint: string
}

export interface ServerStatusResponse {
  hostname: string
  mode: string
  transport: string
  gpu_name: string
  encoder_name: string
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
  getApps: () => requestJson<{ active_app_id: string | null; apps: AppEntryInfo[] }>('/api/apps'),
  launchApp: (appId: string) =>
    requestJson<{ ok: boolean; message: string }>('/api/apps/launch', {
      method: 'POST',
      body: JSON.stringify({ app_id: appId }),
    }),
  stopApp: () =>
    requestJson<{ ok: boolean; message: string }>('/api/apps/stop', {
      method: 'POST',
    }),
  forceIdr: () =>
    requestJson<{ ok: boolean; message: string }>('/api/control/idr', {
      method: 'POST',
    }),
  stopSession: () =>
    requestJson<{ ok: boolean; message: string }>('/api/control/stop-session', {
      method: 'POST',
    }),
}
