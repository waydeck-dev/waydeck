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
  if (b.available) return '无可用编码'
  return '不可用'
}
const backendStateClass = (b: BackendCapability) => {
  if (!b.implemented) return 'off'
  return b.usable ? 'ok' : 'warn'
}

const codecSummary = (b: BackendCapability) => {
  const supported = b.codecs.filter((c) => c.encode).map((c) => codecLabel(c.codec))
  return supported.length ? supported.join(' · ') : '无编码 profile'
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
      aggregateOption(
        cap.backend,
        cap.label,
        cap.implemented,
        [{ cap, device: dev }],
        true,
      ),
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
    return `将按该显卡的厂商适配器优先级，从可用后端（${usable
      .map((o) => o.label)
      .join(' / ')}）中自动选择。`
  }
  return `自动选择离散显卡优先、编码能力最完整的 GPU 与后端（当前可用：${usable
    .map((o) => o.label)
    .join(' / ')}）。`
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
        抽象 AMD / NVIDIA / Intel 显卡与 Vulkan Video、VAAPI、NVENC、QSV 编码协议，
        选择 Waydeck 串流编码使用的 GPU 与后端。整个管线只使用所选的一张显卡，禁止跨显卡拷贝。
      </p>
    </div>
    <div style="display: flex; gap: 8px; flex-wrap: wrap">
      <button class="btn" :disabled="busy" @click="emit('refresh')">重新探测</button>
    </div>
  </div>

  <div v-if="!gpu" class="panel empty-state">正在探测 GPU 与编码器能力…</div>

  <template v-else>
    <div v-if="gpu.single_gpu_pipeline" class="gpu-policy-note">
      <span class="gpu-state-tag ok">单 GPU 管线</span>
      <div>
        <strong>架构约束：整个管线只选择一张显卡</strong>
        <div class="gpu-banner-sub">
          {{
            gpu.pipeline_policy ||
            '合成器 / XWayland / DMA-BUF 零拷贝 / 桌面捕获 / 硬件编码共用同一张 GPU，禁止跨显卡拷贝；所选设备必须同时具备 DRM render node 与 Vulkan 物理设备。'
          }}
        </div>
      </div>
    </div>

    <div v-if="gpu.pending_restart" class="gpu-banner">
      <div>
        <strong>配置已保存，但尚未生效</strong>
        <div class="gpu-banner-sub">
          已保存的选择与当前运行的 GPU / 编码后端不一致，请重启 waydeck-core 服务后生效。
        </div>
      </div>
      <span class="gpu-state-tag warn">待重启</span>
    </div>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">当前生效的 GPU 与编码后端</h2>
        <span v-if="gpu.active" class="gpu-state-tag ok">运行中</span>
        <span v-else class="gpu-state-tag warn">未解析</span>
      </div>
      <div v-if="gpu.active" class="gpu-active-grid">
        <div class="gpu-kv">
          <span class="gpu-kv-label">设备名称</span>
          <span class="gpu-kv-value">{{ gpu.active.device_name }}</span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">厂商</span>
          <span class="gpu-kv-value">
            <span class="gpu-badge" :class="`vendor-${gpu.active.vendor}`">
              {{ vendorLabel(gpu.active.vendor) }}
            </span>
          </span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">编码后端</span>
          <span class="gpu-kv-value">{{ gpu.active.backend_label }} ({{ gpu.active.backend }})</span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">默认 FFmpeg 编码器</span>
          <span class="gpu-kv-value mono">{{ gpu.active.encoder_name }}</span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">DRM 节点</span>
          <span class="gpu-kv-value mono">{{ gpu.active.drm_device || '—' }}</span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">Vulkan 物理设备索引</span>
          <span class="gpu-kv-value mono">
            {{ gpu.active.vulkan_device_index === null ? '—' : `#${gpu.active.vulkan_device_index}` }}
          </span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">设备 ID</span>
          <span class="gpu-kv-value mono">{{ gpu.active.device_id }}</span>
        </div>
        <div class="gpu-kv">
          <span class="gpu-kv-label">适配器说明</span>
          <span class="gpu-kv-value">{{ gpu.active.adapter_notes }}</span>
        </div>
      </div>
      <div v-else class="field-hint" style="padding: 4px 0">
        当前服务尚未解析到 GPU/编码后端（例如 standalone MCP 或仅调试模式）。
      </div>
      <div class="gpu-config-path">
        配置文件：<span class="mono">{{ gpu.config_path }}</span>
        <span class="field-hint">
          · 保存后需重启 waydeck-core 生效；命令行 --gpu / --encoder / --drm-device / --vulkan-device
          的优先级高于 gpu.toml。
        </span>
      </div>
    </section>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">选择显卡</h2>
        <span class="field-hint">共探测到 {{ gpu.devices.length }} 个 GPU 设备</span>
      </div>
      <div class="gpu-grid">
        <button
          type="button"
          class="gpu-card"
          :class="{ active: selectedDevice === 'auto' }"
          :disabled="busy"
          @click="selectDevice('auto')"
        >
          <div class="gpu-card-head">
            <span class="gpu-card-radio" :class="{ on: selectedDevice === 'auto' }"></span>
            <span class="gpu-card-name">自动选择（推荐）</span>
            <span class="gpu-badge">AUTO</span>
          </div>
          <p class="gpu-card-desc">
            按离散显卡优先与编码能力综合评分，自动挑选 GPU，并结合厂商适配器优先级选择编码后端。
          </p>
          <div v-if="gpu.active" class="gpu-card-foot mono">
            当前生效：{{ gpu.active.device_name }} · {{ gpu.active.backend_label }}
          </div>
        </button>

        <button
          v-for="d in gpu.devices"
          :key="d.id"
          type="button"
          class="gpu-card"
          :class="{ active: selectedDevice === d.id, disabled: d.pipeline_ready === false }"
          :disabled="busy || d.pipeline_ready === false"
          :title="d.pipeline_ready === false ? '缺少 DRM render node 或 Vulkan 物理设备，无法用于单 GPU 管线' : undefined"
          @click="selectDevice(d.id)"
        >
          <div class="gpu-card-head">
            <span class="gpu-card-radio" :class="{ on: selectedDevice === d.id }"></span>
            <span class="gpu-card-name">{{ d.name }}</span>
          </div>
          <div class="gpu-badge-row">
            <span class="gpu-badge" :class="`vendor-${d.vendor}`">{{ vendorLabel(d.vendor) }}</span>
            <span class="gpu-badge">{{ d.is_discrete ? '独立显卡' : '集成显卡' }}</span>
            <span class="gpu-badge mono">{{ hexId(d.vendor_id) }}:{{ hexId(d.device_id) }}</span>
            <span class="gpu-badge mono">{{ d.drm_node || '无 DRM 节点' }}</span>
            <span v-if="d.vulkan_device_index !== null" class="gpu-badge mono">
              Vulkan #{{ d.vulkan_device_index }}
            </span>
            <span v-if="d.pipeline_ready === false" class="gpu-state-tag warn">
              不可用于单 GPU 管线
            </span>
          </div>
          <div class="gpu-meta mono">
            <div>ID: {{ d.id }}</div>
            <div v-if="d.pci_bus">
              PCI: {{ d.pci_bus }}<template v-if="d.pci_driver"> · {{ d.pci_driver }}</template>
            </div>
            <div v-if="d.vulkan_driver">Vulkan 驱动: {{ d.vulkan_driver }}</div>
          </div>
          <div class="gpu-backend-summary">
            <div v-for="b in d.backends" :key="b.backend" class="gpu-summary-line">
              <span class="gpu-summary-label">{{ b.label }}</span>
              <span class="gpu-summary-state" :class="backendStateClass(b)">
                {{ backendStateText(b) }}
              </span>
              <span class="gpu-summary-codecs mono">{{ codecSummary(b) }}</span>
            </div>
          </div>
          <p class="gpu-card-desc">{{ d.adapter_notes }}</p>
        </button>
      </div>
      <div v-if="gpu.devices.length === 0" class="empty-state">
        未探测到可用 GPU：请检查 /dev/dri 渲染节点、Vulkan 驱动与 libva。
      </div>
    </section>

    <section class="panel">
      <div class="panel-head">
        <h2 class="panel-title">选择编码后端</h2>
        <span class="field-hint">
          {{ selectedDeviceInfo ? `针对 ${selectedDeviceInfo.name}` : '自动模式下汇总所有已探测设备' }}
        </span>
      </div>
      <div class="gpu-backend-grid">
        <button
          type="button"
          class="gpu-backend-card"
          :class="{ active: selectedBackend === 'auto' }"
          :disabled="busy"
          @click="selectBackend('auto')"
        >
          <div class="gpu-card-head">
            <span class="gpu-card-radio" :class="{ on: selectedBackend === 'auto' }"></span>
            <span class="gpu-card-name">自动（按厂商适配器优先级）</span>
            <span class="gpu-state-tag ok">推荐</span>
          </div>
          <p class="gpu-card-desc">{{ autoBackendHint }}</p>
          <p class="gpu-card-desc" style="color: var(--text-muted)">
            AMD: Vulkan Video → VAAPI · NVIDIA: NVENC → Vulkan → VAAPI · Intel: VAAPI → Vulkan → QSV
            （实际以探测结果为准）
          </p>
        </button>

        <button
          v-for="opt in backendOptions"
          :key="opt.backend"
          type="button"
          class="gpu-backend-card"
          :class="{ active: selectedBackend === opt.backend, disabled: !opt.usable }"
          :disabled="busy || !opt.usable || !opt.implemented"
          :title="opt.notes"
          @click="selectBackend(opt.backend)"
        >
          <div class="gpu-card-head">
            <span class="gpu-card-radio" :class="{ on: selectedBackend === opt.backend }"></span>
            <span class="gpu-card-name">{{ opt.label }}</span>
            <span class="gpu-state-tag" :class="optionStateClass(opt)">
              {{ optionStateText(opt) }}
            </span>
          </div>
          <div class="codec-row">
            <span v-for="c in opt.codecs" :key="c.codec" class="codec-chip" :class="{ ok: c.encode }">
              <span class="codec-mark">{{ c.encode ? '✓' : '—' }}</span>{{ codecLabel(c.codec) }}
            </span>
          </div>
          <p class="gpu-card-desc">{{ opt.notes }}</p>
          <div v-if="opt.features.length" class="gpu-feature-row">
            <span v-for="f in opt.features" :key="f" class="gpu-feature">
              {{ featureLabel(f) }}
            </span>
          </div>
        </button>
      </div>
    </section>

    <section class="panel">
      <div class="gpu-save-bar">
        <div>
          <div class="gpu-save-title">保存到 gpu.toml</div>
          <div class="field-hint">
            保存后写入 <span class="mono">{{ gpu.config_path }}</span>，重启 waydeck-core
            服务后生效；重启前当前串流仍使用上方“当前生效”的 GPU 与后端。
          </div>
        </div>
        <div style="display: flex; gap: 8px; flex-wrap: wrap">
          <button class="btn" :disabled="busy || !dirty" @click="onReset">还原</button>
          <button class="btn btn-primary" :disabled="busy || !dirty" @click="onSave">
            保存 GPU 配置
          </button>
        </div>
      </div>
    </section>
  </template>
</template>
