<script setup lang="ts">
import { computed } from 'vue'
import type { TelemetryPoint } from '../api'

const props = defineProps<{
  points: TelemetryPoint[]
}>()

const W = 560
const H = 120
const PAD = 10

const fpsPath = computed(() => {
  const pts = props.points
  if (pts.length < 2) return ''
  const maxFps = Math.max(60, ...pts.map((p) => p.fps)) * 1.1
  return pts
    .map((p, i) => {
      const x = PAD + (i / (pts.length - 1)) * (W - PAD * 2)
      const y = H - PAD - (Math.min(p.fps, maxFps) / maxFps) * (H - PAD * 2)
      return `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`
    })
    .join(' ')
})

const encodePath = computed(() => {
  const pts = props.points
  if (pts.length < 2) return ''
  const maxEnc = Math.max(3000, ...pts.map((p) => p.encode_us)) * 1.15
  return pts
    .map((p, i) => {
      const x = PAD + (i / (pts.length - 1)) * (W - PAD * 2)
      const y = H - PAD - (Math.min(p.encode_us, maxEnc) / maxEnc) * (H - PAD * 2)
      return `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`
    })
    .join(' ')
})
</script>

<template>
  <div class="spark-wrap">
    <div class="spark-legend">
      <span class="leg-item"><i class="swatch fps"></i>帧率 (FPS)</span>
      <span class="leg-item"><i class="swatch enc"></i>硬编耗时 (µs)</span>
      <span class="leg-count mono">{{ points.length }} 采样</span>
    </div>
    <svg :viewBox="`0 0 ${W} ${H}`" class="spark-svg" preserveAspectRatio="none">
      <line :x1="PAD" :y1="H * 0.25" :x2="W - PAD" :y2="H * 0.25" class="grid-line" />
      <line :x1="PAD" :y1="H * 0.5" :x2="W - PAD" :y2="H * 0.5" class="grid-line" />
      <line :x1="PAD" :y1="H * 0.75" :x2="W - PAD" :y2="H * 0.75" class="grid-line" />
      <path v-if="encodePath" :d="encodePath" class="line-enc" />
      <path v-if="fpsPath" :d="fpsPath" class="line-fps" />
    </svg>
  </div>
</template>

<style scoped>
.spark-wrap {
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.spark-legend {
  display: flex;
  align-items: center;
  gap: 16px;
  font-size: 12px;
  color: var(--text-secondary);
}
.leg-item {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.leg-count {
  margin-left: auto;
  color: var(--text-muted);
}
.swatch {
  display: inline-block;
  width: 10px;
  height: 3px;
  border-radius: 2px;
}
.swatch.fps {
  background: var(--ok);
}
.swatch.enc {
  background: var(--accent);
}
.spark-svg {
  width: 100%;
  height: 120px;
  background: var(--bg-canvas);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
}
.grid-line {
  stroke: #1e2838;
  stroke-width: 1;
}
.line-fps {
  fill: none;
  stroke: var(--ok);
  stroke-width: 2;
}
.line-enc {
  fill: none;
  stroke: var(--accent);
  stroke-width: 1.75;
  stroke-dasharray: 4 2;
}
</style>
