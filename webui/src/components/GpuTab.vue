<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import type {
  BackendCapability,
  CodecCapability,
  GpuConfigPatch,
  GpuDeviceInfo,
  GpuStatusResponse,
} from '../api'

const props = defineProps<{
  gpu: GpuStatusResponse | null
  busy: boolean
}>()

const emit = defineEmits<{
  save: [patch: GpuConfigPatch]
  refresh: []
}>()

const CODEC_ORDER = ['h264', 'hevc', 'av1']
const CODEC_LABELS: Record<string, string> = {
  h264: 'H.264',
  hevc: 'HEVC',
  av1: 'AV1',
}
const VENDOR_LABELS: Record<string, string> = {
  amd: 'AMD',
  nvidia: 'NVIDIA',
  intel: 'Intel',
  other: '其他',
}
const FEATURE_LABELS: Record<string, string> = {
  zero_copy_dmabuf: 'DMA-BUF 零拷贝',
  intra_refresh: 'Intra Refresh',
}

interface BackendOption {
  backend: string
  label: string
  implemented: boolean
  available: boolean
  usable: boolean
  notes: string
  codecs: CodecCapability[]
  features: string[]
  deviceNames: string[]
}

const selectedDevice = ref<string>('auto')
const selectedBackend = ref<string>('auto')

const savedDeviceSelection = computed(() => {
  const g = props.gpu
  if (!g) return 'auto'
  if (g.config.device === 'auto') return 'auto'
  return g.config_device_id ?? g.config.device
})
const savedBackendSelection = computed(() => props.gpu?.config.backend || 'auto')

const dirty = computed(
  () =>
    selectedDevice.value !== savedDeviceSelection.value ||
    selectedBackend.value !== savedBackendSelection.value,
)

const syncFromGpu = (g: GpuStatusResponse) => {
  selectedDevice.value =
    g.config.device === 'auto' ? 'auto' : (g.config_device_id ?? g.config.device)
  selectedBackend.value = g.config.backend || 'auto'
}

watch(
  () => props.gpu,
  (g) => {
    if (g) syncFromGpu(g)
  },
  { immediate: true },
)

const selectedDeviceInfo = computed<GpuDeviceInfo | null>(() => {
  if (selectedDevice.value === 'auto') return null
  return props.gpu?.devices.find((d) => d.id === selectedDevice.value) ?? null
})

const codecLabel = (codec: string) => CODEC_LABELS[codec] ?? codec.toUpperCase()
const vendorLabel = (vendor: string) => VENDOR_LABELS[vendor] ?? vendor.toUpperCase()
const featureLabel = (feature: string) => FEATURE_LABELS[feature] ?? feature
const hexId = (id: number) => `0x${id.toString(16).padStart(4, '0')}`

const backendStateText = (b: BackendCapability) => {
  if (!b.implemented) return '预留接口'
  if (b.usable) return '可用'
  if (b.available) return '无编码 profile'
  return '不可用'
}
const backendStateClass = (b: BackendCapability) => {
  if (!b.implemented) return 'off'
  return b.usable ? 'ok' : 'warn'
}

const codecSummary = (b: BackendCapability) => {
  const supported = b.codecs.filter((c) => c.encode).map((c) => codecLabel(c.codec))
  return supported.length ? supported.join(' / ') : '—'
}

const coreBackends = (d: GpuDeviceInfo) => {
  const preferred = d.backends.filter((b) => b.backend === 'vulkan' || b.backend === 'vaapi' || b.usable)
  return preferred.length > 0 ? preferred : d.backends
}

function aggregateOption(
  backend: string,
  label: string,
  implemented: boolean,
  caps: { cap: BackendCapability; device: GpuDeviceInfo }[],
  singleDevice: boolean,
): BackendOption {
  const usableCaps = caps.filter((c) => c.cap.usable && c.cap.implemented)
  const codecs = CODEC_ORDER.map((codec) => ({
    codec,
    encode: caps.some((c) => c.cap.codecs.some((cc) => cc.codec === codec && cc.encode)),
  }))
  const features = Array.from(new Set(caps.flatMap((c) => c.cap.features)))
  const usable = usableCaps.length > 0
  const available = caps.some((c) => c.cap.available)
  const firstNote = caps.map((c) => c.cap.notes).find((n) => n && n.trim()) ?? ''
  const notes = usable
    ? singleDevice
      ? firstNote
      : `可用设备：${usableCaps.map((c) => c.device.name).join('、')}`
    : firstNote || '当前范围内没有设备支持该编码后端'
  return {
    backend,
    label,
    implemented,
    available,
    usable,
    notes,
    codecs,
    features,
    deviceNames: usableCaps.map((c) => c.device.name),
  }
}

const backendOptions = computed<BackendOption[]>(() => {
  const g = props.gpu
  if (!g) return []
  const dev = selectedDeviceInfo.value
  if (dev) {
    return dev.backends.map((cap) =>
      aggregateOption(cap.backend, cap.label, cap.implemented, [{ cap, device: dev }], true),
    )
  }
  const order = g.backends.length ? g.backends.map((b) => b.backend) : CODEC_ORDER
  const metaByBackend = new Map(g.backends.map((b) => [b.backend, b]))
  const out: BackendOption[] = []
  for (const backend of order) {
    const caps = g.devices
      .filter((d) => d.pipeline_ready !== false)
      .map((d) => {
        const cap = d.backends.find((b) => b.backend === backend)
        return cap ? { cap, device: d } : null
      })
      .filter((x): x is { cap: BackendCapability; device: GpuDeviceInfo } => x !== null)
    const meta = metaByBackend.get(backend)
    if (caps.length === 0) {
      if (!meta) continue
      out.push({
        backend,
        label: meta.label,
        implemented: meta.implemented,
        available: false,
        usable: false,
        notes: meta.implemented
          ? '未探测到支持该编码后端的设备'
          : '后端预留：尚未接入 Waydeck 编码管线',
        codecs: CODEC_ORDER.map((codec) => ({ codec, encode: false })),
        features: [],
        deviceNames: [],
      })
      continue
    }
    out.push(
      aggregateOption(
        backend,
        meta?.label ?? caps[0].cap.label,
        meta?.implemented ?? caps[0].cap.implemented,
        caps,
        false,
      ),
    )
  }
  return out
})

const autoBackendHint = computed(() => {
  const usable = backendOptions.value.filter((o) => o.usable && o.implemented)
  if (usable.length === 0) return '当前选择范围内没有可用的编码后端。'
  if (selectedDeviceInfo.value) {
    return `将按厂商优先级从 ${usable.map((o) => o.label).join(' / ')} 中自动选择。`
  }
  return `优先离散显卡与完整编码能力（当前可用：${usable.map((o) => o.label).join(' / ')}）。`
})

const optionStateText = (opt: BackendOption) => {
  if (!opt.implemented) return '预留接口'
  if (opt.usable) return '可用'
  if (opt.available) return '无可用编码'
  return '不可用'
}
const optionStateClass = (opt: BackendOption) => {
  if (!opt.implemented) return 'off'
  return opt.usable ? 'ok' : 'warn'
}

const activeCodecsText = (opt: BackendOption) => {
  const list = opt.codecs.filter((c) => c.encode).map((c) => codecLabel(c.codec))
  return list.length ? list.join(' · ') : '无编码能力'
}

const selectDevice = (id: string) => {
  if (id === 'auto') {
    selectedDevice.value = id
    return
  }
  const dev = props.gpu?.devices.find((d) => d.id === id)
  if (!dev || dev.pipeline_ready === false) return
  selectedDevice.value = id
  if (selectedBackend.value !== 'auto') {
    const cap = dev.backends.find((b) => b.backend === selectedBackend.value)
    if (!cap || !cap.usable || !cap.implemented) {
      selectedBackend.value = 'auto'
    }
  }
}

const selectBackend = (backend: string) => {
  selectedBackend.value = backend
}

const onReset = () => {
  if (props.gpu) syncFromGpu(props.gpu)
}

const onSave = () => {
  emit('save', {
    device: selectedDevice.value,
    backend: selectedBackend.value,
  })
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">GPU 与编码器</h1>
      <p class="page-desc">
        单 GPU 零拷贝管线：合成器、DMA-BUF 与硬件编码共用同一张显卡。
        <span
          class="hint-tip"
          tabindex="0"
          :data-tip="gpu?.pipeline_policy || '禁止跨显卡拷贝；所选设备必须同时具备 DRM render node 与 Vulkan 物理设备。命令行 --gpu / --encoder 优先级高于 gpu.toml。'"
        >?</span>
      </p>
    </div>
    <div class="page-actions">
      <button class="btn btn-ghost" :disabled="busy" @click="emit('refresh')">重新探测</button>
    </div>
  </div>

  <div v-if="!gpu" class="panel empty-state">正在探测 GPU 与编码器能力…</div>

  <template v-else>
    <div v-if="gpu.pending_restart" class="notice-bar">
      <div>
        <strong>配置已保存，重启后生效</strong>
        <div class="notice-sub">已保存的选择与当前运行后端不一致，请重启 waydeck-core 服务。</div>
      </div>
      <span class="inline-status warn"><i class="status-dot warn"></i>待重启</span>
    </div>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">当前生效配置</h2>
        <span v-if="gpu.active" class="inline-status ok">
          <i class="status-dot ok"></i>运行中
        </span>
        <span v-else class="inline-status warn">
          <i class="status-dot warn"></i>未解析
        </span>
      </div>

      <div v-if="gpu.active" class="kpi-strip" style="margin-bottom: 0; border-bottom: none; padding-bottom: 0">
        <div class="kpi-item">
          <div class="kpi-label">设备名称</div>
          <div class="kpi-value compact">{{ gpu.active.device_name }}</div>
        </div>
        <div class="kpi-item">
          <div class="kpi-label">厂商</div>
          <div class="kpi-value compact">{{ vendorLabel(gpu.active.vendor) }}</div>
        </div>
        <div class="kpi-item">
          <div class="kpi-label">编码后端</div>
          <div class="kpi-value compact">{{ gpu.active.backend_label }}</div>
        </div>
        <div class="kpi-item">
          <div class="kpi-label">默认编码器</div>
          <div class="kpi-value compact mono">{{ gpu.active.encoder_name }}</div>
        </div>
      </div>
      <div v-else class="field-hint">
        当前服务尚未解析到 GPU/编码后端（例如 standalone MCP 或仅调试模式）。
      </div>

      <details class="disclosure">
        <summary>高级细节与配置文件路径</summary>
        <div class="disclosure-body kv-rows">
          <template v-if="gpu.active">
            <div class="kv-row">
              <span class="kv-row-label">DRM 节点</span>
              <span class="kv-row-value mono">{{ gpu.active.drm_device || '—' }}</span>
            </div>
            <div class="kv-row">
              <span class="kv-row-label">Vulkan 设备索引</span>
              <span class="kv-row-value mono">
                {{ gpu.active.vulkan_device_index === null ? '—' : `#${gpu.active.vulkan_device_index}` }}
              </span>
            </div>
            <div class="kv-row">
              <span class="kv-row-label">设备 ID</span>
              <span class="kv-row-value mono">{{ gpu.active.device_id }}</span>
            </div>
            <div class="kv-row">
              <span class="kv-row-label">适配器说明</span>
              <span class="kv-row-value">{{ gpu.active.adapter_notes }}</span>
            </div>
          </template>
          <div class="kv-row">
            <span class="kv-row-label">配置文件</span>
            <span class="kv-row-value mono">{{ gpu.config_path }}</span>
          </div>
          <div class="kv-row">
            <span class="kv-row-label">优先级说明</span>
            <span class="kv-row-value">命令行 --gpu / --encoder / --drm-device / --vulkan-device 优先于 gpu.toml；保存后需重启 waydeck-core。</span>
          </div>
        </div>
      </details>
    </section>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">选择显卡</h2>
        <span class="panel-sub">共 {{ gpu.devices.length }} 个已探测设备</span>
      </div>

      <div class="choice-grid wide">
        <div class="gpu-card-wrap" :class="{ active: selectedDevice === 'auto' }">
          <button
            type="button"
            class="gpu-card-btn"
            :disabled="busy"
            @click="selectDevice('auto')"
          >
            <div class="choice-card-head">
              <span class="choice-radio" :class="{ on: selectedDevice === 'auto' }"></span>
              <span class="choice-title">自动选择（推荐）</span>
              <span class="nav-meta">AUTO</span>
            </div>
            <p class="choice-desc">优先独立显卡与完整硬件编码能力。</p>
            <div v-if="gpu.active" class="choice-meta mono">
              当前：{{ gpu.active.device_name }} · {{ gpu.active.backend_label }}
            </div>
          </button>
        </div>

        <div
          v-for="d in gpu.devices"
          :key="d.id"
          class="gpu-card-wrap"
          :class="{ active: selectedDevice === d.id, disabled: d.pipeline_ready === false }"
        >
          <button
            type="button"
            class="gpu-card-btn"
            :disabled="busy || d.pipeline_ready === false"
            @click="selectDevice(d.id)"
          >
            <div class="choice-card-head">
              <span class="choice-radio" :class="{ on: selectedDevice === d.id }"></span>
              <span class="choice-title">{{ d.name }}</span>
              <span v-if="d.pipeline_ready === false" class="inline-status warn">
                <i class="status-dot warn"></i>不可用
              </span>
            </div>

            <div class="choice-meta">
              <span>{{ vendorLabel(d.vendor) }}</span>
              <span>{{ d.is_discrete ? '独立显卡' : '集成显卡' }}</span>
              <span v-if="d.vulkan_device_index !== null" class="mono">Vulkan #{{ d.vulkan_device_index }}</span>
            </div>

            <div class="gpu-enc-rows">
              <div v-for="b in coreBackends(d)" :key="b.backend" class="gpu-enc-row">
                <span class="inline-status" :class="backendStateClass(b)">
                  <i class="status-dot" :class="backendStateClass(b)"></i>
                  {{ b.label }}
                </span>
                <span class="mono" style="font-size: 11.5px; color: var(--text-muted)">
                  {{ b.usable ? codecSummary(b) : backendStateText(b) }}
                </span>
              </div>
            </div>
          </button>

          <details class="gpu-card-disclosure">
            <summary>设备详情</summary>
            <div class="gpu-detail-list mono">
              <div>PCI ID: {{ hexId(d.vendor_id) }}:{{ hexId(d.device_id) }}</div>
              <div v-if="d.pci_bus">PCI Bus: {{ d.pci_bus }}<template v-if="d.pci_driver"> · {{ d.pci_driver }}</template></div>
              <div>DRM: {{ d.drm_node || '无 DRM 节点' }}</div>
              <div v-if="d.vulkan_driver">Vulkan 驱动: {{ d.vulkan_driver }}</div>
              <div>ID: {{ d.id }}</div>
              <div v-if="d.adapter_notes" style="font-family: var(--font-sans); color: var(--text-secondary); margin-top: 2px">
                {{ d.adapter_notes }}
              </div>
            </div>
          </details>
        </div>
      </div>

      <div v-if="gpu.devices.length === 0" class="empty-state">
        未探测到可用 GPU：请检查 /dev/dri 渲染节点、Vulkan 驱动与 libva。
      </div>
    </section>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">选择编码后端</h2>
        <span class="panel-sub">
          {{ selectedDeviceInfo ? `针对 ${selectedDeviceInfo.name}` : '汇总所有已探测设备' }}
        </span>
      </div>

      <div class="choice-grid wide">
        <button
          type="button"
          class="choice-card"
          :class="{ active: selectedBackend === 'auto' }"
          :disabled="busy"
          @click="selectBackend('auto')"
        >
          <div class="choice-card-head">
            <span class="choice-radio" :class="{ on: selectedBackend === 'auto' }"></span>
            <span class="choice-title">自动（按厂商优先级）</span>
            <span class="inline-status ok"><i class="status-dot ok"></i>推荐</span>
          </div>
          <p class="choice-desc">{{ autoBackendHint }}</p>
        </button>

        <button
          v-for="opt in backendOptions"
          :key="opt.backend"
          type="button"
          class="choice-card"
          :class="{ active: selectedBackend === opt.backend }"
          :disabled="busy || !opt.usable || !opt.implemented"
          :title="opt.notes"
          @click="selectBackend(opt.backend)"
        >
          <div class="choice-card-head">
            <span class="choice-radio" :class="{ on: selectedBackend === opt.backend }"></span>
            <span class="choice-title">{{ opt.label }}</span>
            <span class="inline-status" :class="optionStateClass(opt)">
              <i class="status-dot" :class="optionStateClass(opt)"></i>
              {{ optionStateText(opt) }}
            </span>
          </div>
          <div class="choice-meta mono">{{ activeCodecsText(opt) }}</div>
          <div v-if="opt.features.length" class="choice-meta">
            {{ opt.features.map(featureLabel).join(' · ') }}
          </div>
        </button>
      </div>
    </section>

    <section class="panel">
      <div class="gpu-save-bar">
        <div>
          <div style="font-size: 14px; font-weight: 600">应用显卡与后端配置</div>
          <div class="field-hint">写入 gpu.toml 后需重启 waydeck-core 服务生效。</div>
        </div>
        <div class="page-actions">
          <button class="btn btn-ghost" :disabled="busy || !dirty" @click="onReset">还原</button>
          <button class="btn btn-primary" :disabled="busy || !dirty" @click="onSave">保存 GPU 配置</button>
        </div>
      </div>
    </section>
  </template>
</template>
