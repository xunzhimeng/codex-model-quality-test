<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import AccountIdentity from './AccountIdentity.vue'
import GroupTags from './GroupTags.vue'
import type { Account } from './api'
import { groupsFor } from './directory'
import { accountOptions, filterOptions, monitorLimit, updateSelection, type AccountOption } from './account-picker'

const props = defineProps<{ modelValue: string[]; accounts: Account[]; mode: string }>()
const emit = defineEmits<{ 'update:modelValue': [ids: string[]] }>()
const query = ref(''), group = ref(''), selectedOnly = ref(false)
const selected = computed(() => new Set(props.modelValue))
const groups = computed(() => groupsFor(props.accounts))
const options = computed(() => accountOptions(props.accounts, selected.value, props.mode))
const matches = computed(() => {
  const rows = filterOptions(options.value, query.value, group.value)
  return selectedOnly.value ? rows.filter(row => selected.value.has(row.id)) : rows
})
const isMonitor = computed(() => props.mode === 'monitor' || props.mode === 'monitor_question')
const isQuestion = computed(() => props.mode === 'question' || props.mode === 'monitor_question')
const remaining = computed(() => isMonitor.value ? Math.max(0, monitorLimit - selected.value.size) : Infinity)
const eligible = computed(() => matches.value.filter(row => !row.reason && !selected.value.has(row.id)))
const canRemove = computed(() => matches.value.some(row => selected.value.has(row.id)))

// 分页只限制渲染数量，批量操作始终作用于全部筛选结果
const pageSize = 60
const page = ref(1)
const pages = computed(() => Math.max(1, Math.ceil(matches.value.length / pageSize)))
const visible = computed(() => matches.value.slice((page.value - 1) * pageSize, page.value * pageSize))
const list = ref<HTMLElement>()
watch([query, group, selectedOnly, () => props.mode], () => { page.value = 1 })
watch(pages, count => { page.value = Math.min(page.value, count) })
watch([query, group, selectedOnly, page, () => props.mode], () => {
  if (list.value) list.value.scrollTop = 0
}, { flush: 'post' })
watch(groups, items => {
  if (group.value && group.value !== 'ungrouped' && !items.some(item => item.id === group.value)) group.value = ''
})

function change(rows: AccountOption[], add: boolean) {
  emit('update:modelValue', updateSelection(selected.value, rows, add, props.mode))
}
</script>

<template>
  <section class="picker" aria-label="选择账号">
    <div class="selection-header">
      <div class="inline picker-title">
        <strong>{{ isMonitor ? '监控账号' : '账号' }}</strong>
        <span class="badge healthy" role="status">已选 {{ selected.size }}<template v-if="isMonitor"> / {{ monitorLimit }}</template></span>
      </div>
      <div class="inline global-actions">
        <label class="choice view-toggle"><input v-model="selectedOnly" type="checkbox">只看已选</label>
        <button type="button" class="text-button clear-all" :disabled="!selected.size" @click="emit('update:modelValue', [])">清空全部</button>
      </div>
    </div>
    <div class="filters">
      <input v-model="query" type="search" aria-label="筛选账号" placeholder="搜索别称、邮箱、分组或 ID" @keydown.enter.prevent>
      <select v-model="group" aria-label="按账号分组筛选">
        <option value="">全部分组</option>
        <option value="ungrouped">未分组</option>
        <option v-for="item in groups" :key="item.id" :value="item.id">{{ item.name }}{{ item.enabled ? '' : ' · 已停用' }}</option>
      </select>
    </div>
    <GroupTags v-model="group" :groups="groups" />
    <div class="inline actions batch-bar">
      <span class="muted scope-count num">匹配 {{ matches.length }}</span>
      <div class="inline batch-buttons">
        <button v-if="!selectedOnly" type="button" class="batch-select" :disabled="!remaining || !eligible.length" @click="change(eligible, true)">
          {{ !remaining ? '已达上限' : eligible.length > remaining ? `选择前 ${remaining} 个可选账号` : '选择筛选结果' }}
        </button>
        <button type="button" :disabled="!canRemove" @click="change(matches, false)">取消筛选内已选</button>
      </div>
    </div>
    <div ref="list" class="account-list">
      <label v-for="row in visible" :key="row.id" class="choice option" :class="{ chosen: selected.has(row.id) }">
        <input type="checkbox" :value="row.id" :checked="selected.has(row.id)"
          :disabled="!selected.has(row.id) && (!!row.reason || !remaining)" @change="change([row], !selected.has(row.id))">
        <span class="details">
          <AccountIdentity :account="row.account" :fallback="row.id" />
          <small v-if="row.account">
            {{ row.account.provider }}
            <template v-if="!isQuestion"> · {{ row.account.proxy_configured ? '账号代理' : '服务器直连' }}</template>
          </small>
          <small v-if="row.reason" class="reason">{{ row.reason }}</small>
        </span>
      </label>
      <div v-if="!visible.length" class="empty">{{ selectedOnly && !selected.size ? '尚未选择账号' : '暂无匹配账号' }}</div>
    </div>
    <div v-if="pages > 1" class="inline pagination">
      <button type="button" :disabled="page === 1" @click="page--">上一页</button>
      <select v-model.number="page" aria-label="账号列表页码">
        <option v-for="n in pages" :key="n" :value="n">{{ n }} / {{ pages }}</option>
      </select>
      <button type="button" :disabled="page === pages" @click="page++">下一页</button>
    </div>
  </section>
</template>

<style scoped>
.picker {
  min-width: 0;
  margin-top: 12px;
  padding: 12px;
  border-radius: 11px;
  background: var(--surface-sunken);
}
.selection-header {
  margin: 0 0 10px;
  flex-wrap: wrap;
  gap: 6px 12px;
}
.picker-title { gap: 8px; }
.picker-title > strong { font-size: 14px; font-weight: 650; }
.global-actions { gap: 6px; }
.view-toggle {
  padding: 4px 8px;
  gap: 6px;
  font-size: 12.5px;
  background: var(--surface);
  border-radius: 7px;
}
.view-toggle:has(:checked) { background: var(--tint); color: var(--primary); }
.clear-all { color: var(--muted); }
.clear-all:hover:not(:disabled) { color: var(--danger); background: var(--danger-bg); }
.filters {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-bottom: 8px;
}
.filters input, .filters select { background: var(--surface); }
.filters input { flex: 2 1 200px; }
.filters select { flex: 1 1 150px; max-width: 100%; }
.group-tags { margin-bottom: 8px; }
.batch-bar {
  justify-content: space-between;
  gap: 6px 10px;
  padding: 6px 8px;
  margin-bottom: 8px;
  border-radius: 8px;
  background: var(--surface);
}
.scope-count { font-weight: 550; }
.batch-buttons { gap: 6px; }
.actions button, .pagination button, .pagination select {
  min-height: 30px;
  padding: 4px 10px;
  font-size: 12.5px;
}
.batch-select:not(:disabled) {
  background: var(--tint);
  color: var(--primary);
  font-weight: 550;
}
.batch-select:not(:disabled):hover {
  background: var(--tint-strong);
  color: var(--primary);
}
.account-list {
  grid-template-columns: repeat(auto-fill, minmax(min(100%, 240px), 1fr));
  gap: 6px;
  padding: 2px;
  max-height: 292px;
}
.option {
  align-items: flex-start;
  min-width: 0;
  gap: 8px;
  padding: 9px 10px;
  line-height: 1.4;
  background: var(--surface);
  box-shadow: inset 0 0 0 1px transparent;
}
.option input { margin: 2px 0 0; }
.option:has(:enabled) { cursor: pointer; }
.option:has(:enabled):hover { background: var(--surface-subtle); box-shadow: inset 0 0 0 1px var(--border); }
.option:has(:disabled):not(.chosen) { background: color-mix(in srgb, var(--surface) 60%, transparent); opacity: 0.72; cursor: not-allowed; }
.option.chosen {
  background: var(--tint);
  box-shadow: inset 0 0 0 1.5px color-mix(in srgb, var(--primary) 34%, transparent);
}
.option.chosen:has(:enabled):hover {
  background: color-mix(in srgb, var(--primary) 8%, var(--tint));
}
.details { min-width: 0; }
.reason { color: var(--warning); font-weight: 500; }
.pagination { justify-content: center; margin-top: 10px; gap: 6px; font-size: 13px; }
.pagination select { background-color: var(--surface); }
@media (max-width: 560px) {
  .picker { padding: 10px; }
  .batch-bar { padding: 7px; }
  .batch-buttons { width: 100%; justify-content: flex-start; }
}
</style>
