<script setup lang="ts">
import { ref } from 'vue'
import type { PairedClientInfo, PendingPinInfo } from '../api'

const props = defineProps<{
  pendingPin: PendingPinInfo | null
  clients: PairedClientInfo[]
  busy: boolean
}>()

const emit = defineEmits<{
  submitPin: [pin: string]
  unpair: [uniqueId: string]
  refresh: []
}>()

const pinInput = ref('')

const onSubmit = () => {
  const clean = pinInput.value.trim()
  if (!/^\d{4}$/.test(clean)) return
  emit('submitPin', clean)
  pinInput.value = ''
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">Moonlight 配对管理</h1>
      <p class="page-desc">在 Moonlight 客户端点击此主机发起配对后，将弹窗中的 4 位 PIN 填入下方即可完成绑定。</p>
    </div>
    <button class="btn" :disabled="busy" @click="emit('refresh')">刷新列表</button>
  </div>

  <div v-if="pendingPin" class="pin-banner">
    <div>
      <div style="font-weight: 600; color: var(--warn)">收到来自客户端的配对请求</div>
      <div style="font-size: 13px; color: var(--text-primary); margin-top: 2px">
        设备名: <strong>{{ pendingPin.client_name }}</strong>
        <span class="mono" style="margin-left: 10px; color: var(--text-secondary)">ID: {{ pendingPin.unique_id }}</span>
      </div>
    </div>
    <span class="mono" style="font-size: 12px; color: var(--warn)">已等待 {{ pendingPin.age_secs }}s</span>
  </div>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">输入 4 位配对 PIN</h2>
    </div>
    <form style="display: flex; align-items: center; gap: 12px; flex-wrap: wrap" @submit.prevent="onSubmit">
      <input
        v-model="pinInput"
        class="input-text pin-input mono"
        type="text"
        inputmode="numeric"
        maxlength="4"
        pattern="[0-9]{4}"
        placeholder="0000"
        autocomplete="off"
        required
      />
      <button class="btn btn-primary" type="submit" :disabled="busy || !/^\d{4}$/.test(pinInput.trim())">
        提交 PIN 配对
      </button>
      <span class="field-hint">支持提前输入 PIN 或在 Moonlight 弹出 PIN 框后提交。</span>
    </form>
  </section>

  <section class="panel">
    <div class="panel-head">
      <h2 class="panel-title">已配对客户端 ({{ clients.length }})</h2>
    </div>
    <table v-if="clients.length > 0" class="data-table">
      <thead>
        <tr>
          <th>客户端 Unique ID</th>
          <th>证书 SHA-256 指纹</th>
          <th style="width: 110px">操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="c in clients" :key="c.unique_id">
          <td class="mono">{{ c.unique_id }}</td>
          <td class="mono" style="color: var(--text-secondary); font-size: 12px">
            {{ c.fingerprint.slice(0, 24) }}…{{ c.fingerprint.slice(-12) }}
          </td>
          <td>
            <button class="btn btn-sm btn-danger" :disabled="busy" @click="emit('unpair', c.unique_id)">
              解除配对
            </button>
          </td>
        </tr>
      </tbody>
    </table>
    <div v-else class="empty-state">
      尚无已配对的 Moonlight 客户端。在局域网 Moonlight 中添加此主机并点击配对即可。
    </div>
  </section>
</template>
