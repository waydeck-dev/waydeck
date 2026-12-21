<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue'
import {
  api,
  computeScaledResolution,
  type ActiveSessionInfo,
  type RateControlStrategy,
  type ResolutionPreset,
  type TuningConfig,
} from '../api'

const props = defineProps<{
  config: TuningConfig
  activeSession: ActiveSessionInfo | null
  liveBitrateKbps: number
  activeFecPct: number
  hasActiveSession: boolean
  busy: boolean
}>()

const emit = defineEmits<{
  save: [patch: Partial<TuningConfig>]
}>()

const draft = reactive<TuningConfig>({ ...props.config })
const dirtyFields = ref<Set<keyof TuningConfig>>(new Set())

watch(
  () => props.config,
  (next) => {
    const keys = Object.keys(next) as (keyof TuningConfig)[]
    for (const k of keys) {
      if (!dirtyFields.value.has(k)) {
        ;(draft as Record<string, unknown>)[k] = next[k]
      }
    }
  },
  { deep: true },
)

const hasPendingEdits = computed(() => dirtyFields.value.size > 0)

const markDirty = (field: keyof TuningConfig) => {
  const next = new Set(dirtyFields.value)
  next.add(field)
  dirtyFields.value = next
}

const applyChanges = () => {
  const patch: Partial<TuningConfig> = {}
  if (dirtyFields.value.size === 0) {
    Object.assign(patch, draft)
  } else {
    for (const k of dirtyFields.value) {
      ;(patch as Record<string, unknown>)[k] = draft[k]
    }
  }
  dirtyFields.value = new Set()
  emit('save', patch)
}

const selectStrategy = (strategy: RateControlStrategy) => {
  draft.rate_control_strategy = strategy
  const next = new Set(dirtyFields.value)
  next.delete('rate_control_strategy')
  dirtyFields.value = next
  // Hot-switch strategy immediately without clobbering active session bitrate or other sliders.
  emit('save', { rate_control_strategy: strategy })
}

const selectResolutionPreset = (preset: ResolutionPreset) => {
  draft.resolution_preset = preset
  const next = new Set(dirtyFields.value)
  next.delete('resolution_preset')
  dirtyFields.value = next
  // Hot-switch scaled resolution immediately without clobbering bitrate or strategy.
  emit('save', { resolution_preset: preset })
}

const baseResolution = computed(() => {
  if (props.activeSession) {
    return {
      width: props.activeSession.negotiated_width || props.activeSession.width,
      height: props.activeSession.negotiated_height || props.activeSession.height,
    }
  }
  return {
    width: props.config.default_width || 2560,
    height: props.config.default_height || 1664,
  }
})

interface ResolutionCard {
  value: ResolutionPreset
  title: string
  badge: string
  desc: string
}

const resolutionCards: ResolutionCard[] = [
  {
    value: 'native',
    title: '原生分辨率',
    badge: '100% 原始',
    desc: '直接按客户端协商的原生像素输出，保留最高清晰度。',
  },
  {
    value: '1080p',
    title: '1080p 等比',
    badge: '高清均衡',
    desc: '按客户端原生比例换算至短边 1080px，全屏无黑边且大幅降低码率压力。',
  },
  {
    value: '860p',
    title: '860p 等比',
    badge: '掌机 / 弱网',
    desc: '按原生比例换算至短边 860px，适合 4–10 Mbps 远程公网或小屏设备。',
  },
  {
    value: '720p',
    title: '720p 等比',
    badge: '极致省流',
    desc: '按原生比例换算至短边 720px，低码率下保持清晰锐利与高帧率。',
  },
]

const resolvedCardMeta = (preset: ResolutionPreset) => {
  const base = baseResolution.value
  const scaled = computeScaledResolution(base.width, base.height, preset)
  const pct = Math.round(((scaled.width * scaled.height) / Math.max(1, base.width * base.height)) * 100)
  return { ...scaled, pct }
}

const activeResolved = computed(() => resolvedCardMeta(draft.resolution_preset))

interface StrategyCard {
  value: RateControlStrategy
  title: string
  badge: string
  desc: string
  specs: string[]
}

const strategyCards: StrategyCard[] = [
  {
    value: 'fixed',
    title: '固定码率',
    badge: '有线 LAN',
    desc: '锁定目标码率与基础 FEC，禁用服务端自动降质，适合千兆/2.5G 有线直连。',
    specs: ['无自动降码率', '锁定 FEC', '最低波动'],
  },
  {
    value: 'quality',
    title: '画质优先',
    badge: '保守动态',
    desc: '容忍短暂抖动，仅在持续严重丢包时微幅退避，保留较高画质下限并更快恢复。',
    specs: ['连续 3 次丢包触发', '下限 40%', 'FEC 上限 25%'],
  },
  {
    value: 'balanced',
    title: '均衡动态',
    badge: '推荐',
    desc: '自动过滤良性抖动重排，在真实链路拥塞时平滑降码率并动态补强 FEC。',
    specs: ['连续 2 次丢包触发', '下限 1.5 Mbps', 'FEC 上限 25%'],
  },
  {
    value: 'smooth',
    title: '流畅优先',
    badge: '公网 / 弱网',
    desc: '遇到高延迟或丢包立即大幅降码率并强化 FEC，以画质换取不卡顿的帧节奏。',
    specs: ['单次丢包即响应', '下限 800 kbps', 'FEC 上限 30%'],
  },
]

interface ScenePreset {
  id: string
  label: string
  patch: Partial<TuningConfig>
}

const scenePresets: ScenePreset[] = [
  {
    id: 'lan-wired',
    label: '有线局域网（低延迟）',
    patch: {
      rate_control_strategy: 'fixed',
      bitrate_kbps: 80000,
      pacing_fraction: 0.1,
      max_pacing_us: 1000,
      fec_percentage: 10,
      min_required_fec_packets: 1,
      force_fixed_pacing: true,
    },
  },
  {
    id: 'wifi-lan',
    label: 'Wi-Fi 局域网（丝滑推荐）',
    patch: {
      rate_control_strategy: 'balanced',
      bitrate_kbps: 40000,
      pacing_fraction: 0.25,
      max_pacing_us: 2500,
      fec_percentage: 20,
      min_required_fec_packets: 2,
      force_fixed_pacing: true,
    },
  },
  {
    id: 'wan-smooth',
    label: '公网 / 弱网 WAN（保流畅）',
    patch: {
      rate_control_strategy: 'smooth',
      bitrate_kbps: 12000,
      pacing_fraction: 0.35,
      max_pacing_us: 5000,
      fec_percentage: 20,
      min_required_fec_packets: 2,
      force_fixed_pacing: true,
    },
  },
]

const applyPreset = (preset: ScenePreset) => {
  Object.assign(draft, preset.patch)
  dirtyFields.value = new Set()
  emit('save', { ...preset.patch })
}

const activeStrategyMeta = computed(
  () => strategyCards.find((s) => s.value === draft.rate_control_strategy) ?? strategyCards[2],
)

const toggleMacosKeymap = () => {
  const next = !draft.macos_keymap
  draft.macos_keymap = next
  emit('save', { macos_keymap: next })
}

const clipTarget = ref<'auto' | 'host' | 'kde'>('auto')
const clipText = ref('')
const clipStatus = ref('')
const clipBusy = ref(false)

const pullClipboard = async () => {
  clipBusy.value = true
  clipStatus.value = ''
  try {
    const res = await api.getClipboard(clipTarget.value)
    clipText.value = res.text
    clipStatus.value = `已从 ${res.target} (${res.wayland_display}) 读取 ${res.text.length} 字符`
  } catch (e) {
    clipStatus.value = `读取失败: ${e instanceof Error ? e.message : String(e)}`
  } finally {
    clipBusy.value = false
  }
}

const pushClipboard = async () => {
  clipBusy.value = true
  clipStatus.value = ''
  try {
    const res = await api.setClipboard(clipText.value, clipTarget.value)
    clipStatus.value = `已写入 ${res.target} (${res.wayland_display}) · ${res.bytes} 字节`
  } catch (e) {
    clipStatus.value = `写入失败: ${e instanceof Error ? e.message : String(e)}`
  } finally {
    clipBusy.value = false
  }
}

const copyLocalClipboard = async () => {
  try {
    await navigator.clipboard.writeText(clipText.value)
    clipStatus.value = '已复制到本机剪贴板'
  } catch (e) {
    clipStatus.value = `复制到本机失败: ${e instanceof Error ? e.message : String(e)}`
  }
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">串流策略与参数调优</h1>
      <p class="page-desc">
        按网络环境即时切换串流调控策略，或微调码率、发包摊平与 RS-FEC 冗余。标有“实时生效”的项目均支持会话内热更新。
      </p>
    </div>
    <div style="display: flex; gap: 8px; flex-wrap: wrap">
      <button class="btn btn-primary" :disabled="busy" @click="applyChanges">
        {{ hasPendingEdits ? `应用调参 (${dirtyFields.size})` : '应用调参' }}
      </button>
    </div>
  </div>

  <!-- 串流策略选择面板 -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">自适应串流策略</h2>
      <span class="tag-live">点击立即生效</span>
    </div>

    <div class="live-strategy-bar">
      <div>
        当前策略：<strong style="color: var(--text-primary)">{{ activeStrategyMeta.title }}</strong>
        <span class="mono" style="margin-left: 6px; color: var(--text-muted)">({{ draft.rate_control_strategy }})</span>
      </div>
      <div class="live-strategy-metrics mono">
        <span v-if="hasActiveSession">
          实时输出: <strong style="color: var(--accent)">{{ (liveBitrateKbps / 1000).toFixed(1) }} Mbps</strong>
          / 上限 {{ (config.bitrate_kbps / 1000).toFixed(1) }} Mbps
        </span>
        <span v-else>
          待机目标码率: <strong style="color: var(--text-primary)">{{ (config.bitrate_kbps / 1000).toFixed(1) }} Mbps</strong>
        </span>
        <span>
          实时 FEC: <strong style="color: var(--text-primary)">{{ activeFecPct }}%</strong>
        </span>
      </div>
    </div>

    <div class="strategy-grid">
      <button
        v-for="card in strategyCards"
        :key="card.value"
        type="button"
        class="strategy-card"
        :class="{ active: draft.rate_control_strategy === card.value }"
        :disabled="busy"
        @click="selectStrategy(card.value)"
      >
        <div class="strategy-card-head">
          <span class="strategy-name">{{ card.title }}</span>
          <span v-if="draft.rate_control_strategy === card.value" class="tag-live">已启用</span>
          <span v-else class="tag-next">{{ card.badge }}</span>
        </div>
        <div class="strategy-desc">{{ card.desc }}</div>
        <div class="strategy-specs">
          <span v-for="spec in card.specs" :key="spec" class="strategy-spec mono">{{ spec }}</span>
        </div>
      </button>
    </div>

    <div class="preset-bar">
      <span style="font-size: 12px; color: var(--text-secondary)">一键网络场景预设（联动策略 + 码率 + 整形 + FEC）：</span>
      <div class="preset-actions">
        <button
          v-for="preset in scenePresets"
          :key="preset.id"
          type="button"
          class="btn btn-sm"
          :disabled="busy"
          @click="applyPreset(preset)"
        >
          {{ preset.label }}
        </button>
      </div>
    </div>
  </section>

  <!-- 等比分辨率缩放面板 -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">等比分辨率缩放（保持客户端原生全屏比例）</h2>
      <span class="tag-live">点击立即生效</span>
    </div>

    <div class="live-strategy-bar">
      <div>
        <template v-if="hasActiveSession">
          客户端协商原生：
          <strong class="mono" style="color: var(--text-primary)">
            {{ baseResolution.width }}×{{ baseResolution.height }}
          </strong>
          <span style="margin: 0 6px; color: var(--text-muted)">→</span>
          实际输出：
          <strong class="mono" style="color: var(--accent)">
            {{ activeResolved.width }}×{{ activeResolved.height }}
          </strong>
        </template>
        <template v-else>
          按默认参考尺寸
          <strong class="mono" style="color: var(--text-primary)">
            {{ baseResolution.width }}×{{ baseResolution.height }}
          </strong>
          预览换算（Moonlight 接入后自动按客户端原生比例实时计算）
        </template>
      </div>
      <div class="live-strategy-metrics mono">
        <span>像素量: <strong style="color: var(--text-primary)">{{ activeResolved.pct }}%</strong></span>
        <span>无黑边全屏填充</span>
      </div>
    </div>

    <div class="strategy-grid">
      <button
        v-for="card in resolutionCards"
        :key="card.value"
        type="button"
        class="strategy-card"
        :class="{ active: draft.resolution_preset === card.value }"
        :disabled="busy"
        @click="selectResolutionPreset(card.value)"
      >
        <div class="strategy-card-head">
          <span class="strategy-name">{{ card.title }}</span>
          <span v-if="draft.resolution_preset === card.value" class="tag-live">已启用</span>
          <span v-else class="tag-next">{{ card.badge }}</span>
        </div>
        <div class="strategy-desc">{{ card.desc }}</div>
        <div class="strategy-specs">
          <span class="strategy-spec mono">
            {{ resolvedCardMeta(card.value).width }}×{{ resolvedCardMeta(card.value).height }}
          </span>
          <span class="strategy-spec mono">{{ resolvedCardMeta(card.value).pct }}% 像素</span>
        </div>
      </button>
    </div>
    <p class="field-hint" style="margin: 10px 0 0">
      客户端 Moonlight 保持选择设备原生分辨率（如 MacBook / iPhone 全屏比例），服务端按短边档位等比缩放并 4px 对齐；支持会话中热切换，若个别客户端解码器未自动适应，重连一次即可生效。
    </p>
  </section>

  <!-- 码率、发包整形与 FEC 细调 -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">码率与抗抖动发包整形</h2>
    </div>
    <div class="form-grid">
      <div class="field">
        <div class="field-row">
          <label>目标 / 上限码率: <span class="mono">{{ (draft.bitrate_kbps / 1000).toFixed(1) }} Mbps</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.bitrate_kbps"
          type="range"
          min="1500"
          :max="Math.max(150000, draft.max_bitrate_kbps)"
          step="500"
          @input="markDirty('bitrate_kbps')"
        />
        <span class="field-hint">客户端总码率上限；服务端会自动扣除 FEC、音频与协议开销后换算视频编码码率，确保实际输出不超过该值（支持 1.5 Mbps 弱网至 150 Mbps 局域网）。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>发包摊平比例: <span class="mono">{{ Math.round(draft.pacing_fraction * 100) }}%</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.pacing_fraction"
          type="range"
          min="0"
          max="0.5"
          step="0.05"
          @input="markDirty('pacing_fraction')"
        />
        <span class="field-hint">将大帧 UDP 分片均匀分散在帧周期内，消除 Wi-Fi/路由器微突发排队。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>单帧整形上限: <span class="mono">{{ draft.max_pacing_us }} µs</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.max_pacing_us"
          type="range"
          min="0"
          max="8000"
          step="250"
          @input="markDirty('max_pacing_us')"
        />
        <span class="field-hint">限制最大发包延展窗口（Wi-Fi 建议 1500–2500 µs，弱网 WAN 建议 4000–5000 µs）。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>基础 RS-FEC 冗余: <span class="mono">{{ draft.fec_percentage }}%</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.fec_percentage"
          type="range"
          min="0"
          max="40"
          step="5"
          @input="markDirty('fec_percentage')"
        />
        <span class="field-hint">有线局域网可设 10–15%，Wi-Fi / 公网建议 20% 防止丢包触发 IDR 顿挫。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>最小 FEC 校验包数: <span class="mono">{{ draft.min_required_fec_packets }}</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.min_required_fec_packets"
          type="range"
          min="0"
          max="6"
          step="1"
          @input="markDirty('min_required_fec_packets')"
        />
        <span class="field-hint">小 P 帧至少附带的校验分片数。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>帧节拍模式</label>
          <span class="tag-next">下次会话</span>
        </div>
        <label class="toggle-row">
          <input
            v-model="draft.force_fixed_pacing"
            type="checkbox"
            @change="markDirty('force_fixed_pacing')"
          />
          <span>强制固定帧周期（禁用动态 PLL）</span>
        </label>
        <span class="field-hint">Moonlight 客户端默认采用固定帧周期；Native 客户端关闭后启用虚拟 VSync PLL。</span>
      </div>
    </div>
  </section>

  <!-- 远程桌面：macOS 键盘映射 & 共享剪贴板 -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">远程桌面：键盘映射与共享剪贴板</h2>
      <span class="tag-live">实时生效</span>
    </div>
    <div class="form-grid" style="margin-bottom: 14px">
      <div class="field" style="grid-column: 1 / -1">
        <label class="switch-row" style="cursor: pointer">
          <input
            :checked="draft.macos_keymap"
            type="checkbox"
            @change="toggleMacosKeymap"
          />
          <span>启用 macOS 键盘映射（互换 Command ⌘ ↔ Control ⌃）</span>
        </label>
        <span class="field-hint">
          从 MacBook 使用 Moonlight 连接 Linux 桌面或隔离 KDE 时开启，使 Cmd+C / Cmd+V / Cmd+W / Cmd+T 等快捷键映射为 Ctrl 组合键；也可通过环境变量 <code>WAYDECK_MACOS_KEYMAP=1</code> 默认开启。
        </span>
      </div>
    </div>
    <div class="field">
      <div class="field-row" style="gap: 8px; flex-wrap: wrap">
        <label>共享剪贴板（通过 WebUI 与宿主机 / 隔离 KDE 同步）</label>
        <select v-model="clipTarget" class="input-text" style="width: auto">
          <option value="auto">自动（跟随当前会话）</option>
          <option value="host">宿主机 Desktop</option>
          <option value="kde">隔离 KDE 桌面</option>
        </select>
      </div>
      <textarea
        v-model="clipText"
        class="input-text mono"
        rows="4"
        placeholder="在此粘贴要发送到远程桌面的文本，或点击“读取远程剪贴板”..."
        style="width: 100%; resize: vertical; margin-top: 8px"
      />
      <div style="display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-top: 8px">
        <button class="btn btn-primary" :disabled="clipBusy" @click="pushClipboard">
          发送到远程剪贴板
        </button>
        <button class="btn" :disabled="clipBusy" @click="pullClipboard">
          读取远程剪贴板
        </button>
        <button class="btn" :disabled="!clipText" @click="copyLocalClipboard">
          复制到本机
        </button>
        <span v-if="clipStatus" class="field-hint" style="margin: 0">{{ clipStatus }}</span>
      </div>
      <span class="field-hint" style="margin-top: 6px; display: block">
        注：标准 Moonlight 协议本身不包含双向剪贴板同步通道，这里通过宿主机 <code>wl-copy</code> / <code>wl-paste</code> 与 WebUI 桥接。
      </span>
    </div>
  </section>

  <!-- 默认会话规格 -->
  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">默认会话规格</h2>
    </div>
    <div class="form-grid">
      <div class="field">
        <div class="field-row">
          <label>默认宽度 (px)</label>
          <span class="tag-next">下次会话</span>
        </div>
        <input
          v-model.number="draft.default_width"
          class="input-text mono"
          type="number"
          min="640"
          max="7680"
          @input="markDirty('default_width')"
        />
      </div>
      <div class="field">
        <div class="field-row">
          <label>默认高度 (px)</label>
          <span class="tag-next">下次会话</span>
        </div>
        <input
          v-model.number="draft.default_height"
          class="input-text mono"
          type="number"
          min="480"
          max="4320"
          @input="markDirty('default_height')"
        />
      </div>
      <div class="field">
        <div class="field-row">
          <label>默认帧率 (FPS)</label>
          <span class="tag-next">下次会话</span>
        </div>
        <input
          v-model.number="draft.default_fps"
          class="input-text mono"
          type="number"
          min="30"
          max="240"
          @input="markDirty('default_fps')"
        />
      </div>
    </div>
  </section>
</template>
