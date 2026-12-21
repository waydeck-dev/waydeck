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
      <p class="page-desc">
        实时监控零拷贝硬编管线状态与帧率稳定性。
        <span class="mono" style="color: var(--text-muted)">{{ status.gpu_name }} / {{ status.encoder_name }}</span>
      </p>
    </div>
    <div class="page-actions">
      <button class="btn btn-ghost" :disabled="busy || !status.active_session" @click="emit('forceIdr')">
        强制 IDR
      </button>
      <button class="btn btn-danger-ghost" :disabled="busy || !status.active_session" @click="emit('stopSession')">
        停止会话
      </button>
      <button class="btn btn-primary" @click="emit('copyHost')">
        复制 Moonlight 地址 · <span class="mono">{{ hostAddress() }}</span>
      </button>
    </div>
  </div>

  <section class="panel">
    <div class="kpi-strip">
      <div class="kpi-item">
        <div class="kpi-label">输出帧率</div>
        <div class="kpi-value mono">{{ status.fps.toFixed(1) }}<span class="kpi-unit">FPS</span></div>
      </div>
      <div class="kpi-item">
        <div class="kpi-label">硬编耗时</div>
        <div class="kpi-value mono">{{ status.encode_us }}<span class="kpi-unit">µs</span></div>
      </div>
      <div class="kpi-item">
        <div class="kpi-label">色彩转换</div>
        <div class="kpi-value mono">{{ status.compute_us }}<span class="kpi-unit">µs</span></div>
      </div>
      <div class="kpi-item">
        <div class="kpi-label">实测码率</div>
        <div class="kpi-value mono">{{ (status.bitrate_kbps / 1000).toFixed(1) }}<span class="kpi-unit">Mbps</span></div>
      </div>
      <div class="kpi-item">
        <div class="kpi-label">已发帧 / 关键帧</div>
        <div class="kpi-value mono">{{ status.frames_sent }}<span class="kpi-unit">/ {{ status.idr_count }}</span></div>
      </div>
    </div>

    <div style="padding-top: 4px">
      <SignalSparkline :points="status.history" />
    </div>
  </section>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">活动会话与快捷控制</h2>
      <button v-if="status.active_app_id" class="btn btn-sm btn-danger-ghost" :disabled="busy" @click="emit('stopApp')">
        停止应用 ({{ status.active_app_id }})
      </button>
    </div>

    <div class="kv-rows">
      <div class="kv-row">
        <span class="kv-row-label">当前会话</span>
        <span v-if="status.active_session" class="kv-row-value mono">
          <span class="inline-status ok" style="margin-right: 8px">
            <i class="status-dot ok"></i>在线
          </span>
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
        </span>
        <span v-else class="kv-row-value" style="color: var(--text-muted)">
          空闲，等待 Moonlight 客户端接入
        </span>
      </div>

      <div class="kv-row" style="align-items: center">
        <span class="kv-row-label">串流调控策略</span>
        <div class="kv-row-value" style="display: flex; align-items: center; gap: 12px; flex-wrap: wrap">
          <div class="segmented" role="group" aria-label="串流调控策略">
            <button
              v-for="s in quickStrategies"
              :key="s.value"
              type="button"
              class="seg-btn"
              :class="{ active: status.config.rate_control_strategy === s.value }"
              :disabled="busy"
              @click="emit('changeStrategy', s.value)"
            >
              {{ s.label }}
            </button>
          </div>
          <span class="mono" style="font-size: 12px; color: var(--text-muted)">
            FEC {{ status.active_fec_pct }}%
          </span>
        </div>
      </div>

      <div class="kv-row" style="align-items: center">
        <span class="kv-row-label">等比分辨率档位</span>
        <div class="kv-row-value" style="display: flex; align-items: center; gap: 12px; flex-wrap: wrap">
          <div class="segmented" role="group" aria-label="等比分辨率档位">
            <button
              v-for="r in quickResolutions"
              :key="r.value"
              type="button"
              class="seg-btn"
              :class="{ active: status.config.resolution_preset === r.value }"
              :disabled="busy"
              @click="emit('changeResolution', r.value)"
            >
              {{ r.label }}
            </button>
          </div>
          <span class="mono" style="font-size: 12px; color: var(--text-muted)">
            {{ previewResLabel() }}
          </span>
        </div>
      </div>

      <div v-if="status.active_gpu" class="kv-row">
        <span class="kv-row-label">GPU / 编码后端</span>
        <span class="kv-row-value mono">
          {{ status.active_gpu.device_name }} · {{ status.active_gpu.backend_label }}
          ({{ status.active_gpu.encoder_name }})
        </span>
      </div>
    </div>

    <details class="disclosure">
      <summary>宿主机端口与运行细节</summary>
      <div class="disclosure-body kv-rows">
        <div class="kv-row">
          <span class="kv-row-label">运行模式 / 传输层</span>
          <span class="kv-row-value mono">{{ status.mode }} / {{ status.transport }}</span>
        </div>
        <div class="kv-row">
          <span class="kv-row-label">Wayland 合成器</span>
          <span class="kv-row-value mono">{{ status.wayland_display || '未启用 (test-pattern 模式)' }}</span>
        </div>
        <div v-if="status.active_gpu?.drm_device" class="kv-row">
          <span class="kv-row-label">DRM 渲染节点</span>
          <span class="kv-row-value mono">{{ status.active_gpu.drm_device }}</span>
        </div>
        <div v-if="status.unique_id" class="kv-row">
          <span class="kv-row-label">主机 UUID</span>
          <span class="kv-row-value mono">{{ status.unique_id }}</span>
        </div>
        <div v-if="status.ports" class="kv-row">
          <span class="kv-row-label">Moonlight 端口族</span>
          <span class="kv-row-value mono">
            HTTP {{ status.ports.http }} · HTTPS {{ status.ports.https }} · RTSP {{ status.ports.rtsp }} ·
            Video {{ status.ports.video }} · Control {{ status.ports.control }} · Audio {{ status.ports.audio }}
          </span>
        </div>
      </div>
    </details>
  </section>
</template>
