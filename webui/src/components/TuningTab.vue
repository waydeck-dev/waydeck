<script setup lang="ts">
import { reactive, watch } from 'vue'
import type { TuningConfig } from '../api'

const props = defineProps<{
  config: TuningConfig
  busy: boolean
}>()

const emit = defineEmits<{
  save: [patch: Partial<TuningConfig>]
}>()

const draft = reactive<TuningConfig>({ ...props.config })
let dirty = false

watch(
  () => props.config,
  (next) => {
    if (!dirty) {
      Object.assign(draft, next)
    }
  },
  { deep: true },
)

const markDirty = () => {
  dirty = true
}

const applyChanges = () => {
  dirty = false
  emit('save', { ...draft })
}

const resetRecommended = () => {
  draft.bitrate_kbps = 40000
  draft.pacing_fraction = 0.25
  draft.max_pacing_us = 2500
  draft.fec_percentage = 20
  draft.min_required_fec_packets = 2
  draft.force_fixed_pacing = true
  dirty = true
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">串流参数调优</h1>
      <p class="page-desc">
        标有“实时生效”的参数会直接热更新至当前编码器与发包整形器，无需重启会话。
      </p>
    </div>
    <div style="display: flex; gap: 8px">
      <button class="btn" :disabled="busy" @click="resetRecommended">恢复丝滑推荐值</button>
      <button class="btn btn-primary" :disabled="busy" @click="applyChanges">应用调参</button>
    </div>
  </div>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">码率与抗抖动发包整形</h2>
    </div>
    <div class="form-grid">
      <div class="field">
        <div class="field-row">
          <label>目标码率: <span class="mono">{{ (draft.bitrate_kbps / 1000).toFixed(1) }} Mbps</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.bitrate_kbps"
          type="range"
          min="5000"
          :max="Math.max(150000, draft.max_bitrate_kbps)"
          step="1000"
          @input="markDirty"
        />
        <span class="field-hint">动态更新 Vulkan 硬编目标码率（CBR + 紧 2 帧 VBV）。</span>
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
          max="0.45"
          step="0.05"
          @input="markDirty"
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
          max="5000"
          step="250"
          @input="markDirty"
        />
        <span class="field-hint">限制最大发包延展窗口（建议 1500–2500 µs），兼顾低延迟与平滑度。</span>
      </div>

      <div class="field">
        <div class="field-row">
          <label>视频 RS-FEC 冗余: <span class="mono">{{ draft.fec_percentage }}%</span></label>
          <span class="tag-live">实时生效</span>
        </div>
        <input
          v-model.number="draft.fec_percentage"
          type="range"
          min="0"
          max="40"
          step="5"
          @input="markDirty"
        />
        <span class="field-hint">有线局域网可设 10–15%，Wi-Fi 建议 20% 防止丢包触发 IDR 顿挫。</span>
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
          @input="markDirty"
        />
        <span class="field-hint">小 P 帧至少附带的校验分片数。</span>
      </div>
    </div>
  </section>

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
        <input v-model.number="draft.default_width" class="input-text mono" type="number" min="640" max="7680" @input="markDirty" />
      </div>
      <div class="field">
        <div class="field-row">
          <label>默认高度 (px)</label>
          <span class="tag-next">下次会话</span>
        </div>
        <input v-model.number="draft.default_height" class="input-text mono" type="number" min="480" max="4320" @input="markDirty" />
      </div>
      <div class="field">
        <div class="field-row">
          <label>默认帧率 (FPS)</label>
          <span class="tag-next">下次会话</span>
        </div>
        <input v-model.number="draft.default_fps" class="input-text mono" type="number" min="30" max="240" @input="markDirty" />
      </div>
    </div>
  </section>
</template>
