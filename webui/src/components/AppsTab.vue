<script setup lang="ts">
import type { AppEntryInfo } from '../api'

defineProps<{
  apps: AppEntryInfo[]
  activeAppId: string | null
  mode: string
  busy: boolean
}>()

const emit = defineEmits<{
  launch: [appId: string]
  stop: []
  refresh: []
}>()
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">应用目录与启停</h1>
      <p class="page-desc">
        在隔离的 Smithay 无头 Wayland + XWayland + PipeWire 会话中直接启动或停止游戏与启动器。
      </p>
    </div>
    <div style="display: flex; gap: 8px">
      <button v-if="activeAppId" class="btn btn-danger" :disabled="busy" @click="emit('stop')">
        停止当前应用
      </button>
      <button class="btn" :disabled="busy" @click="emit('refresh')">刷新目录</button>
    </div>
  </div>

  <section class="panel">
    <table v-if="apps.length > 0" class="data-table">
      <thead>
        <tr>
          <th>应用名称</th>
          <th>分类</th>
          <th>命令</th>
          <th>状态</th>
          <th style="width: 120px">操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="app in apps" :key="app.id">
          <td>
            <div style="font-weight: 500">{{ app.title }}</div>
            <div class="mono" style="font-size: 11px; color: var(--text-muted)">{{ app.id }}</div>
          </td>
          <td style="color: var(--text-secondary)">{{ app.category }}</td>
          <td class="mono" style="color: var(--text-secondary); font-size: 12px">{{ app.command }}</td>
          <td>
            <span v-if="app.running" class="status-pill live"><i class="pulse-dot"></i>运行中</span>
            <span v-else-if="app.available" class="status-pill">就绪</span>
            <span v-else class="status-pill" style="opacity: 0.55">未安装</span>
          </td>
          <td>
            <button
              v-if="app.running"
              class="btn btn-sm btn-danger"
              :disabled="busy"
              @click="emit('stop')"
            >
              停止
            </button>
            <button
              v-else
              class="btn btn-sm btn-primary"
              :disabled="busy || !app.available || mode !== 'compositor'"
              :title="mode !== 'compositor' ? '需要以 --mode compositor 启动服务端' : ''"
              @click="emit('launch', app.id)"
            >
              启动
            </button>
          </td>
        </tr>
      </tbody>
    </table>
    <div v-else class="empty-state">暂无配置的应用条目。</div>
  </section>
</template>
