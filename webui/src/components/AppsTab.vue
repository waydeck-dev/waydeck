<script setup lang="ts">
import { reactive, ref } from 'vue'
import type { AppEntryInfo, UpsertAppPayload } from '../api'

defineProps<{
  apps: AppEntryInfo[]
  configPath: string
  activeAppId: string | null
  mode: string
  busy: boolean
}>()

const emit = defineEmits<{
  launch: [appId: string]
  stop: []
  refresh: []
  save: [payload: UpsertAppPayload]
  delete: [appId: string]
}>()

const showEditor = ref(false)
const editingId = ref<string | null>(null)
const form = reactive({
  id: '',
  title: '',
  category: 'Launcher',
  description: '',
  cover: '',
  command: '',
  argsText: '',
  isolated_dbus: true,
})

const openCreate = () => {
  editingId.value = null
  form.id = ''
  form.title = ''
  form.category = 'Launcher'
  form.description = ''
  form.cover = ''
  form.command = ''
  form.argsText = ''
  form.isolated_dbus = true
  showEditor.value = true
}

const openEdit = (app: AppEntryInfo) => {
  editingId.value = app.id
  form.id = app.id
  form.title = app.title
  form.category = app.category
  form.description = app.description ?? ''
  form.cover = app.cover ?? ''
  form.command = app.command
  form.argsText = app.args.join(' ')
  form.isolated_dbus = app.isolated_dbus
  showEditor.value = true
}

const cancelEdit = () => {
  showEditor.value = false
  editingId.value = null
}

const submitForm = () => {
  const args = form.argsText
    .split(/\s+/)
    .map((s) => s.trim())
    .filter(Boolean)
  emit('save', {
    id: form.id.trim(),
    title: form.title.trim(),
    category: form.category.trim() || 'Launcher',
    description: form.description.trim(),
    cover: form.cover.trim() || null,
    command: form.command.trim(),
    args,
    isolated_dbus: form.isolated_dbus,
  })
  showEditor.value = false
  editingId.value = null
}

const confirmDelete = (app: AppEntryInfo) => {
  if (window.confirm(`确定删除应用「${app.title}」(${app.id}) 吗？`)) {
    emit('delete', app.id)
  }
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">应用管理</h1>
      <p class="page-desc">
        用于直接启动单体游戏启动器或程序（默认内置 <strong>Lutris</strong> 与 <strong>Steam Big Picture</strong>），每个应用可自定义描述与封面图（PNG/SVG），增删后实时热更新 Moonlight 列表。
      </p>
      <p v-if="configPath" class="mono" style="margin-top: 4px; font-size: 11px; color: var(--text-muted)">
        配置文件: {{ configPath }}
      </p>
    </div>
    <div style="display: flex; gap: 8px; flex-wrap: wrap">
      <button v-if="activeAppId" class="btn btn-danger" :disabled="busy" @click="emit('stop')">
        停止当前应用
      </button>
      <button class="btn btn-primary" :disabled="busy" @click="openCreate">添加应用</button>
      <button class="btn" :disabled="busy" @click="emit('refresh')">刷新目录</button>
    </div>
  </div>

  <section v-if="showEditor" class="panel" style="margin-bottom: 16px">
    <div class="panel-head">
      <div class="panel-title">{{ editingId ? `编辑应用：${editingId}` : '添加应用' }}</div>
      <button class="btn btn-sm" @click="cancelEdit">取消</button>
    </div>
    <form class="form-grid" @submit.prevent="submitForm">
      <div class="field">
        <label>应用 ID</label>
        <input
          v-model="form.id"
          class="input-text mono"
          placeholder="例如: heroic / retroarch"
          :disabled="Boolean(editingId)"
          required
        />
        <span class="field-hint">仅支持字母、数字、- 和 _</span>
      </div>
      <div class="field">
        <label>显示名称</label>
        <input v-model="form.title" class="input-text" placeholder="例如: Heroic Games Launcher" required />
      </div>
      <div class="field">
        <label>分类</label>
        <input v-model="form.category" class="input-text" placeholder="Launcher" />
      </div>
      <div class="field">
        <label>启动命令</label>
        <input v-model="form.command" class="input-text mono" placeholder="例如: retroarch" required />
      </div>
      <div class="field" style="grid-column: 1 / -1">
        <label>应用描述（显示在 Moonlight 封面底部）</label>
        <input
          v-model="form.description"
          class="input-text"
          placeholder="例如: Epic / GOG / Amazon game launcher"
          required
        />
      </div>
      <div class="field" style="grid-column: 1 / -1">
        <label>自定义封面路径（可选，支持 PNG / SVG）</label>
        <input
          v-model="form.cover"
          class="input-text mono"
          placeholder="留空则自动生成含标题与描述的 600×800 封面，如 /path/to/cover.png"
        />
      </div>
      <div class="field" style="grid-column: 1 / -1">
        <label>启动参数（空格分隔，可选）</label>
        <input v-model="form.argsText" class="input-text mono" placeholder="例如: --fullscreen 或 -gamepadui" />
        <span class="field-hint">支持大屏模式的启动器建议填全屏/大屏参数（如 RetroArch 填 --fullscreen，Steam 填 -gamepadui）。</span>
      </div>
      <div class="field-row" style="grid-column: 1 / -1; justify-content: space-between; align-items: center">
        <label style="display: flex; align-items: center; gap: 8px; cursor: pointer">
          <input v-model="form.isolated_dbus" type="checkbox" />
          <span>隔离 D-Bus 会话（推荐，避免与宿主机桌面单实例冲突）</span>
        </label>
        <div style="display: flex; gap: 8px">
          <button type="button" class="btn" @click="cancelEdit">取消</button>
          <button type="submit" class="btn btn-primary" :disabled="busy">保存</button>
        </div>
      </div>
    </form>
  </section>

  <section class="panel">
    <table v-if="apps.length > 0" class="data-table">
      <thead>
        <tr>
          <th>应用名称</th>
          <th>分类</th>
          <th>命令 / 参数</th>
          <th>状态</th>
          <th style="width: 220px">操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="app in apps" :key="app.id">
          <td>
            <div style="font-weight: 500">{{ app.title }}</div>
            <div v-if="app.description" style="font-size: 12px; color: var(--text-secondary)">
              {{ app.description }}
            </div>
            <div class="mono" style="font-size: 11px; color: var(--text-muted)">
              {{ app.id }}<span v-if="app.cover"> · 自定义封面</span>
            </div>
          </td>
          <td style="color: var(--text-secondary)">{{ app.category }}</td>
          <td class="mono" style="color: var(--text-secondary); font-size: 12px">
            {{ app.command }}{{ app.args.length ? ' ' + app.args.join(' ') : '' }}
          </td>
          <td>
            <span v-if="app.running" class="status-pill live"><i class="pulse-dot"></i>运行中</span>
            <span v-else-if="app.available" class="status-pill">就绪</span>
            <span v-else class="status-pill" style="opacity: 0.55">未安装</span>
          </td>
          <td>
            <div style="display: flex; gap: 6px; flex-wrap: nowrap">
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
              <button class="btn btn-sm" :disabled="busy" @click="openEdit(app)">编辑</button>
              <button
                class="btn btn-sm btn-danger"
                :disabled="busy || app.running"
                :title="app.running ? '请先停止该应用后再删除' : ''"
                @click="confirmDelete(app)"
              >
                删除
              </button>
            </div>
          </td>
        </tr>
      </tbody>
    </table>
    <div v-else class="empty-state">暂无配置的应用条目，点击右上角「添加应用」新增。</div>
  </section>
</template>
