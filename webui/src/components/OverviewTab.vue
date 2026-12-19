<script setup lang="ts">
import {
  computeScaledResolution,
  type RateControlStrategy,
  type ResolutionPreset,
  type ServerStatusResponse,
} from '../api'
import SignalSparkline from './SignalSparkline.vue'

const props = defineProps<{
  status: ServerStatusResponse
  busy: boolean
}>()

const emit = defineEmits<{
  forceIdr: []
  stopSession: []
  stopApp: []
  copyHost: []
  changeStrategy: [strategy: RateControlStrategy]
  changeResolution: [preset: ResolutionPreset]
}>()

const quickStrategies: { value: RateControlStrategy; label: string }[] = [
  { value: 'fixed', label: '固定码率' },
  { value: 'quality', label: '画质优先' },
  { value: 'balanced', label: '均衡动态' },
  { value: 'smooth', label: '流畅优先' },
]

const quickResolutions: { value: ResolutionPreset; label: string }[] = [
  { value: 'native', label: '原生' },
  { value: '1080p', label: '1080p' },
  { value: '860p', label: '860p' },
  { value: '720p', label: '720p' },
]

const previewResLabel = () => {
  const s = props.status.active_session
  const baseW = s ? s.negotiated_width || s.width : props.status.config.default_width
  const baseH = s ? s.negotiated_height || s.height : props.status.config.default_height
  const res = computeScaledResolution(baseW, baseH, props.status.config.resolution_preset)
  return `${res.width}×${res.height}`
}

const hostAddress = () => {
  const host = window.location.hostname || '127.0.0.1'
  const port = props.status.ports?.http ?? 47989
  return port === 47989 ? host : `${host}:${port}`
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">总览与实时控制</h1>
      <p class="page-desc">实时监控宿主机 Vulkan 零拷贝硬编管线状态、帧率稳定性与网络端口。</p>
    </div>
    <div style="display: flex; gap: 8px; flex-wrap: wrap">
      <button class="btn" @click="emit('copyHost')">复制 Moonlight 地址: <span class="mono">{{ hostAddress() }}</span></button>
      <button class="btn" :disabled="busy || !status.active_session" @click="emit('forceIdr')">强制关键帧 (IDR)</button>
      <button class="btn btn-danger" :disabled="busy || !status.active_session" @click="emit('stopSession')">停止串流会话</button>
    </div>
  </div>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">实时信号指标</h2>
      <span class="mono" style="font-size: 12px; color: var(--text-secondary)">
        {{ status.gpu_name }} / {{ status.encoder_name }}
      </span>
    </div>
    <div class="metric-grid">
      <div class="metric-box">
        <div class="metric-label">输出帧率</div>
        <div class="metric-value mono">{{ status.fps.toFixed(1) }}<span class="metric-unit">FPS</span></div>
      </div>
      <div class="metric-box">
        <div class="metric-label">Vulkan 硬编耗时</div>
        <div class="metric-value mono">{{ status.encode_us }}<span class="metric-unit">µs</span></div>
      </div>
      <div class="metric-box">
        <div class="metric-label">色彩转换耗时</div>
        <div class="metric-value mono">{{ status.compute_us }}<span class="metric-unit">µs</span></div>
      </div>
      <div class="metric-box">
        <div class="metric-label">实测码率</div>
        <div class="metric-value mono">{{ (status.bitrate_kbps / 1000).toFixed(1) }}<span class="metric-unit">Mbps</span></div>
      </div>
      <div class="metric-box">
        <div class="metric-label">已发帧 / 关键帧</div>
        <div class="metric-value mono">{{ status.frames_sent }}<span class="metric-unit">/ {{ status.idr_count }} IDR</span></div>
      </div>
    </div>

    <div style="margin-top: 16px">
      <SignalSparkline :points="status.history" />
    </div>
  </section>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">活动会话与宿主机端口</h2>
      <button v-if="status.active_app_id" class="btn btn-sm btn-danger" :disabled="busy" @click="emit('stopApp')">
        停止应用 ({{ status.active_app_id }})
      </button>
    </div>
    <table class="data-table">
      <tbody>
        <tr>
          <th style="width: 180px">当前会话</th>
          <td v-if="status.active_session" class="mono">
            {{ status.active_session.client_name }} ({{ status.active_session.peer }}) —
            <template
              v-if="
                status.active_session.negotiated_width &&
                (status.active_session.negotiated_width !== status.active_session.width ||
                  status.active_session.negotiated_height !== status.active_session.height)
              "
            >
              {{ status.active_session.negotiated_width }}×{{ status.active_session.negotiated_height }} →
            </template>
            {{ status.active_session.width }}×{{ status.active_session.height }}@{{ status.active_session.fps_num }}Hz
            [{{ status.active_session.codec }}]
          </td>
          <td v-else style="color: var(--text-muted)">空闲，等待 Moonlight 客户端接入</td>
        </tr>
        <tr>
          <th>串流调控策略</th>
          <td>
            <div class="strategy-pill-row">
              <button
                v-for="s in quickStrategies"
                :key="s.value"
                type="button"
                class="strategy-pill"
                :class="{ active: status.config.rate_control_strategy === s.value }"
                :disabled="busy"
                @click="emit('changeStrategy', s.value)"
              >
                {{ s.label }}
              </button>
            </div>
            <span class="mono" style="margin-left: 10px; font-size: 12px; color: var(--text-muted)">
              FEC {{ status.active_fec_pct }}%
            </span>
          </td>
        </tr>
        <tr>
          <th>等比分辨率档位</th>
          <td>
            <div class="strategy-pill-row">
              <button
                v-for="r in quickResolutions"
                :key="r.value"
                type="button"
                class="strategy-pill"
                :class="{ active: status.config.resolution_preset === r.value }"
                :disabled="busy"
                @click="emit('changeResolution', r.value)"
              >
                {{ r.label }}
              </button>
            </div>
            <span class="mono" style="margin-left: 10px; font-size: 12px; color: var(--text-muted)">
              {{ previewResLabel() }}
            </span>
          </td>
        </tr>
        <tr>
          <th>运行模式 / 传输层</th>
          <td class="mono">{{ status.mode }} / {{ status.transport }}</td>
        </tr>
        <tr v-if="status.active_gpu">
          <th>GPU / 编码后端</th>
          <td class="mono">
            {{ status.active_gpu.device_name }} · {{ status.active_gpu.backend_label }}
            ({{ status.active_gpu.encoder_name }})
            <template v-if="status.active_gpu.drm_device">
              · {{ status.active_gpu.drm_device }}
            </template>
          </td>
        </tr>
        <tr>
          <th>Wayland 合成器</th>
          <td class="mono">{{ status.wayland_display || '未启用 (test-pattern 模式)' }}</td>
        </tr>
        <tr v-if="status.unique_id">
          <th>主机 UUID</th>
          <td class="mono">{{ status.unique_id }}</td>
        </tr>
        <tr v-if="status.ports">
          <th>Moonlight 端口族</th>
          <td class="mono">
            HTTP {{ status.ports.http }} · HTTPS {{ status.ports.https }} · RTSP {{ status.ports.rtsp }} ·
            Video {{ status.ports.video }} · Control {{ status.ports.control }} · Audio {{ status.ports.audio }}
          </td>
        </tr>
      </tbody>
    </table>
  </section>
</template>
