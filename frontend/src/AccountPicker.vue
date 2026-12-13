<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import AccountIdentity from './AccountIdentity.vue'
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
const remaining = computed(() => props.mode === 'monitor' ? Math.max(0, monitorLimit - selected.value.size) : Infinity)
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
      <div class="inline">
        <strong>{{ mode === 'monitor' ? '监控账号' : '账号' }}</strong>
        <span class="badge healthy" role="status">已选 {{ selected.size }}<template v-if="mode === 'monitor'"> / {{ monitorLimit }}</template></span>
        <span class="muted">匹配 {{ matches.length }}</span>
      </div>
      <div class="inline actions">
        <label class="choice"><input v-model="selectedOnly" type="checkbox">只看已选</label>
        <button v-if="!selectedOnly" type="button" :disabled="!remaining || !eligible.length" @click="change(eligible, true)">
          {{ !remaining ? '已达上限' : eligible.length > remaining ? `选择前 ${remaining} 个可选账号` : '选择筛选结果' }}
        </button>
        <button type="button" :disabled="!canRemove" @click="change(matches, false)">取消筛选内已选</button>
        <button type="button" class="text-button" :disabled="!selected.size" @click="emit('update:modelValue', [])">清空全部</button>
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
    <div ref="list" class="account-list">
      <label v-for="row in visible" :key="row.id" class="choice option" :class="{ chosen: selected.has(row.id) }">
        <input type="checkbox" :value="row.id" :checked="selected.has(row.id)"
          :disabled="!selected.has(row.id) && (!!row.reason || !remaining)" @change="change([row], !selected.has(row.id))">
        <span class="details">
          <AccountIdentity :account="row.account" :fallback="row.id" />
          <small v-if="row.account">
            {{ row.account.provider }} · {{ row.account.authentication_kind }}
            <template v-if="mode !== 'question'"> · {{ row.account.proxy_configured ? '账号代理' : '服务器直连' }}</template>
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
.picker { min-width: 0; }
.selection-header { flex-wrap: wrap; gap: 6px 12px; }
.actions, .pagination { gap: 6px; font-size: 13px; }
.actions .choice { padding: 5px 2px; gap: 4px; }
button, .pagination select { min-height: 31px; padding: 5px 8px; }
.filters { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 8px; }
.filters input { flex: 2 1 220px; }
.filters select { flex: 1 1 150px; max-width: 100%; text-overflow: ellipsis; }
.filters :is(input,select):enabled:hover:not(:focus) { outline: 2px solid var(--primary); outline-offset: 2px; }
.account-list { grid-template-columns: repeat(auto-fill, minmax(min(100%, 245px), 1fr)); gap: 4px; padding: 6px; max-height: 280px; }
.option { align-items: flex-start; min-width: 0; gap: 7px; line-height: 1.4; }
.option input { margin: 2px 0 0; }
.option:has(:enabled) { cursor: pointer; }
.option:has(:disabled):not(.chosen) { background: transparent; cursor: not-allowed; }
.option.chosen { background: var(--tint); }
.option.chosen:has(:enabled):hover { background: color-mix(in srgb, var(--primary) 10%, var(--tint)); }
.details { min-width: 0; }
.reason { color: var(--warning); }
.pagination { justify-content: center; margin-top: 8px; }
</style>
