<script setup lang="ts">
import { ref } from 'vue'
import type { PluginEntryInfo, RegistryPluginInfo } from '../api'

defineProps<{
  plugins: PluginEntryInfo[]
  registryPlugins: RegistryPluginInfo[]
  registryUrl: string
  registryLoading: boolean
  registryError: string | null
  searchPaths: string[]
  activePluginId: string | null
  mode: string
  busy: boolean
}>()

const emit = defineEmits<{
  launch: [pluginId: string]
  stop: []
  reload: []
  refreshRegistry: []
  install: [payload: { url: string; id?: string; official?: boolean }]
  uninstall: [pluginId: string]
}>()

const customUrl = ref('')

const kindLabel = (kind: string) => {
  switch (kind) {
    case 'desktop':
      return '无头桌面'
    case 'session':
      return '隔离会话'
    case 'tool':
      return '扩展工具'
    default:
      return kind
  }
}

const submitCustomInstall = () => {
  const url = customUrl.value.trim()
  if (!url) return
  emit('install', { url, official: false })
  customUrl.value = ''
}

const confirmUninstall = (plugin: PluginEntryInfo) => {
  if (window.confirm(`确定卸载插件「${plugin.name}」(${plugin.id}) 吗？`)) {
    emit('uninstall', plugin.id)
  }
}
</script>

<template>
  <div class="page-header">
    <div>
      <h1 class="page-title">插件管理</h1>
      <p class="page-desc">
        插件用于承载嵌套 Wayland 桌面、独立配置隔离层与多依赖运行时（如无头 KDE Plasma 桌面），与「应用管理」里的单体启动器解耦维护。安装、卸载或重扫后免重启热更新 Moonlight 列表。
      </p>
    </div>
    <div style="display: flex; gap: 8px; flex-wrap: wrap">
      <button v-if="activePluginId" class="btn btn-danger" :disabled="busy" @click="emit('stop')">
        停止当前插件
      </button>
      <button class="btn" :disabled="busy" @click="emit('reload')">重新扫描本地</button>
    </div>
  </div>

  <!-- 已安装插件 -->
  <section style="display: flex; flex-direction: column; gap: 12px">
    <div style="display: flex; align-items: center; justify-content: space-between">
      <h2 class="panel-title">已安装插件（{{ plugins.length }}）</h2>
    </div>

    <div v-if="plugins.length > 0" class="plugin-grid">
      <article v-for="plugin in plugins" :key="plugin.id" class="panel plugin-card">
        <div class="plugin-card-head">
          <div>
            <div class="plugin-title-row">
              <h3 class="plugin-name">{{ plugin.name }}</h3>
              <span class="tag-next mono">v{{ plugin.version }}</span>
              <span class="tag-live">{{ kindLabel(plugin.kind) }}</span>
              <span v-if="plugin.is_official" class="tag-live">官方</span>
              <span v-else-if="plugin.user_installed" class="tag-next">用户目录</span>
              <span v-else class="tag-next">系统目录</span>
            </div>
            <div class="mono plugin-id">{{ plugin.id }}</div>
          </div>
          <div>
            <span v-if="plugin.running" class="status-pill live"><i class="pulse-dot"></i>运行中</span>
            <span v-else-if="plugin.available" class="status-pill">就绪</span>
            <span v-else class="status-pill pending">依赖未就绪</span>
          </div>
        </div>

        <p v-if="plugin.description" class="plugin-desc">{{ plugin.description }}</p>

        <div class="plugin-meta mono">
          <div>目录：{{ plugin.dir }}</div>
          <div>入口：{{ plugin.entrypoint }}</div>
          <div v-if="plugin.source_url">来源：{{ plugin.source_url }}</div>
        </div>

        <div v-if="plugin.requires.length > 0 || !plugin.entrypoint_executable" class="plugin-deps">
          <span class="plugin-deps-label">环境依赖：</span>
          <span
            v-if="!plugin.entrypoint_executable"
            class="dep-chip missing"
            title="入口文件不存在或缺少可执行权限 (chmod +x)"
          >
            入口不可执行
          </span>
          <span
            v-for="req in plugin.requires"
            :key="req"
            class="dep-chip mono"
            :class="plugin.missing_requires.includes(req) ? 'missing' : 'ok'"
          >
            {{ req }}
          </span>
        </div>

        <div class="plugin-card-foot">
          <div class="plugin-links">
            <span v-if="plugin.author" style="color: var(--text-muted); font-size: 12px">
              维护者：{{ plugin.author }}
            </span>
            <a
              v-if="plugin.homepage"
              :href="plugin.homepage"
              target="_blank"
              rel="noopener noreferrer"
              class="plugin-link"
            >
              项目主页 ↗
            </a>
          </div>
          <div style="display: flex; gap: 6px; flex-wrap: wrap">
            <button
              v-if="plugin.running"
              class="btn btn-sm btn-danger"
              :disabled="busy"
              @click="emit('stop')"
            >
              停止
            </button>
            <button
              v-else
              class="btn btn-sm btn-primary"
              :disabled="busy || !plugin.available || mode !== 'compositor'"
              :title="
                mode !== 'compositor'
                  ? '需要以 --mode compositor 启动服务端'
                  : !plugin.available
                    ? '请先安装缺失依赖或检查入口权限'
                    : ''
              "
              @click="emit('launch', plugin.id)"
            >
              启动插件
            </button>
            <button
              v-if="plugin.source_url && plugin.user_installed"
              class="btn btn-sm"
              :disabled="busy || plugin.running"
              :title="plugin.running ? '请先停止插件再更新' : '从来源地址重新拉取更新'"
              @click="emit('install', { url: plugin.source_url, id: plugin.id, official: plugin.is_official })"
            >
              更新
            </button>
            <button
              v-if="plugin.user_installed"
              class="btn btn-sm btn-danger"
              :disabled="busy || plugin.running"
              :title="plugin.running ? '请先停止插件再卸载' : ''"
              @click="confirmUninstall(plugin)"
            >
              卸载
            </button>
          </div>
        </div>
      </article>
    </div>

    <div v-else class="panel empty-state">
      暂未发现已安装的插件。可以从下方「官方插件市场」一键安装，或通过第三方链接安装。
    </div>
  </section>

  <!-- 官方插件发现与安装 -->
  <section class="panel" style="display: flex; flex-direction: column; gap: 14px">
    <div class="panel-head" style="margin-bottom: 0">
      <div>
        <div class="panel-title">官方插件市场</div>
        <div v-if="registryUrl" class="mono" style="font-size: 11px; color: var(--text-muted); margin-top: 2px">
          索引源：{{ registryUrl }}
        </div>
      </div>
      <button class="btn btn-sm" :disabled="busy || registryLoading" @click="emit('refreshRegistry')">
        {{ registryLoading ? '拉取中…' : '刷新官方索引' }}
      </button>
    </div>

    <div v-if="registryError" class="empty-state" style="color: var(--danger); padding: 12px">
      获取官方插件索引失败：{{ registryError }}
    </div>
    <div v-else-if="registryLoading && registryPlugins.length === 0" class="empty-state" style="padding: 12px">
      正在拉取官方插件列表…
    </div>
    <div v-else-if="registryPlugins.length > 0" class="plugin-grid">
      <article
        v-for="item in registryPlugins"
        :key="item.id"
        style="
          background: var(--bg-elevated);
          border: 1px solid var(--border-subtle);
          border-radius: var(--radius-sm);
          padding: 14px 16px;
          display: flex;
          flex-direction: column;
          gap: 10px;
        "
      >
        <div class="plugin-card-head">
          <div>
            <div class="plugin-title-row">
              <strong style="font-size: 14px">{{ item.name }}</strong>
              <span class="tag-next mono">v{{ item.version }}</span>
              <span class="tag-live">{{ kindLabel(item.kind) }}</span>
            </div>
            <div class="mono plugin-id">{{ item.id }}</div>
          </div>
          <span v-if="item.installed && !item.update_available" class="status-pill">已安装</span>
          <span v-else-if="item.update_available" class="status-pill pending">可更新</span>
        </div>

        <p v-if="item.description" class="plugin-desc" style="font-size: 12px">{{ item.description }}</p>

        <div v-if="item.requires.length > 0" class="plugin-deps">
          <span class="plugin-deps-label" style="font-size: 11px">依赖：</span>
          <span v-for="req in item.requires" :key="req" class="dep-chip mono">{{ req }}</span>
        </div>

        <div class="plugin-card-foot" style="padding-top: 8px">
          <a
            v-if="item.homepage"
            :href="item.homepage"
            target="_blank"
            rel="noopener noreferrer"
            class="plugin-link"
          >
            项目主页 ↗
          </a>
          <span v-else></span>
          <button
            class="btn btn-sm btn-primary"
            :disabled="busy"
            @click="emit('install', { url: item.install_url, id: item.id, official: true })"
          >
            {{ item.update_available ? '更新插件' : item.installed ? '重新安装' : '安装插件' }}
          </button>
        </div>
      </article>
    </div>
    <div v-else class="empty-state" style="padding: 12px">官方索引暂无可安装插件。</div>
  </section>

  <!-- 第三方插件安装（通过链接） -->
  <section class="panel">
    <div class="panel-head" style="margin-bottom: 10px">
      <div class="panel-title">通过链接安装第三方插件</div>
    </div>
    <form style="display: flex; gap: 8px; flex-wrap: wrap" @submit.prevent="submitCustomInstall">
      <input
        v-model="customUrl"
        class="input-text mono"
        style="flex: 1; min-width: 260px"
        placeholder="支持 Git 仓库或 .tar.gz / .tgz 链接，如 https://github.com/user/waydeck-plugin-xxx.git"
        required
      />
      <button type="submit" class="btn btn-primary" :disabled="busy || !customUrl.trim()">
        安装
      </button>
    </form>
    <p class="field-hint" style="margin: 8px 0 0">
      插件将以你的当前用户权限运行，请仅安装来源可信的仓库。Waydeck 会自动校验根目录下的 <code class="mono">plugin.toml</code> 与入口路径安全性，安装至用户目录后免重启生效。
    </p>
  </section>

  <section v-if="searchPaths.length > 0" class="panel">
    <div class="panel-title" style="margin-bottom: 8px; font-size: 13px; color: var(--text-secondary)">
      本地插件扫描路径（按优先级从高到低覆盖）
    </div>
    <ul class="search-path-list mono" style="margin: 0; text-align: left">
      <li v-for="p in searchPaths" :key="p">{{ p }}</li>
    </ul>
  </section>
</template>
