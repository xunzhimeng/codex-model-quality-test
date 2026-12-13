<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import AccountIdentity from './AccountIdentity.vue'
import type { Account, TestRecord } from './api'
import { groupsFor, inGroup, matchesAccount } from './directory'
import { matchesQuality, qualityRows, qualityStates, sources, type QualityPage } from './quality'
import { resultView } from './result'

const props = defineProps<{ page: QualityPage; accounts: Account[]; records: TestRecord[]; loading: boolean }>()
const emit = defineEmits<{ detail: [record: TestRecord]; probe: [accountId: string, model?: string]; monitor: [] }>()
const query = ref(''), group = ref(''), source = ref(''), status = ref('')
const home = computed(() => props.page === 'home')
const groups = computed(() => groupsFor(props.accounts))
const accountsById = computed(() => new Map(props.accounts.map(account => [account.id, account])))
const rows = computed(() => qualityRows(props.page, props.records))
const matching = computed(() => rows.value.filter(row => {
  const account = accountsById.value.get(row.record.account_id)
  return (!source.value || row.source === source.value) && inGroup(account, group.value)
    && (matchesQuality(row, query.value) || matchesAccount(account, query.value))
}))
const counts = computed(() => {
  const states = new Set(qualityStates(props.page))
  for (const row of matching.value) states.add(row.record.status)
  if (status.value) states.add(status.value)
  return ['', ...states].map(state => ({
    state, label: state ? resultView({ status: state }).label : '全部',
    count: state ? matching.value.filter(row => row.record.status === state).length : matching.value.length,
  }))
})
const visible = computed(() => matching.value.filter(row => !status.value || row.record.status === status.value))
const pageNumber = ref(1), pageSize = 10
const pages = computed(() => Math.max(1, Math.ceil(visible.value.length / pageSize)))
const pageRows = computed(() => visible.value.slice((pageNumber.value - 1) * pageSize, pageNumber.value * pageSize))
watch([query, group, source, status], () => { pageNumber.value = 1 })
watch(pages, count => { pageNumber.value = Math.min(pageNumber.value, count) })
watch(groups, items => {
  if (group.value && group.value !== 'ungrouped' && !items.some(item => item.id === group.value)) group.value = ''
})
function clearFilters() { query.value = group.value = source.value = status.value = '' }
watch(() => props.page, clearFilters)
function time(record: TestRecord) { return new Date(record.started_at_ms).toLocaleString('zh-CN', { hour12: false }) }
</script>

<template>
  <section class="panel quality" :aria-busy="loading">
    <div class="section-head">
      <strong>{{ home ? '各账号与模型的最近探针' : '最近报错' }}</strong>
      <span v-if="loading" class="muted" role="status">正在加载</span>
      <div v-if="home && (rows.length || !loading)" class="inline">
        <button class="text-button" @click="emit('monitor')">查看监控</button>
        <button class="primary" :disabled="loading" @click="emit('probe', '')">新建探针</button>
      </div>
      <span v-if="!home" class="muted">仅统计插件保留的调用失败和未取得判定记录</span>
    </div>
    <template v-if="rows.length">
      <div class="filters">
        <input v-model="query" type="search" aria-label="搜索记录" placeholder="搜索账号、模型或结果">
        <select v-model="group" aria-label="账号分组">
          <option value="">全部分组</option>
          <option value="ungrouped">未分组</option>
          <option v-for="item in groups" :key="item.id" :value="item.id">{{ item.name }}</option>
        </select>
        <select v-model="source" aria-label="记录来源">
          <option value="">全部来源</option>
          <option v-for="(label, id) in sources" :key="id" :value="id">{{ label }}</option>
        </select>
      </div>
      <div class="inline counts" role="group" aria-label="按结果筛选">
        <button v-for="item in counts" :key="item.state" :aria-pressed="status === item.state"
          @click="status = item.state">
          <i v-if="item.state" :class="item.state" />{{ item.label }} <b>{{ item.count }}</b>
        </button>
      </div>
      <article v-for="{ record, sourceLabel, result, reason, trail } in pageRows" :key="record.id" class="entry">
        <AccountIdentity :account="accountsById.get(record.account_id)" :fallback="record.account_name || record.account_id" />
        <div>
          <strong>{{ record.model }}</strong>
          <small>{{ sourceLabel }} · {{ time(record) }}</small>
        </div>
        <div>
          <span class="badge" :class="result.className">{{ result.label }}</span>
          <small v-if="reason" class="reason">{{ reason }}</small>
          <div v-if="trail.length > 1" class="trail" role="group" aria-label="近期探针，从左到右由旧到新">
            <button v-for="point in trail" :key="point.id"
              :title="`${time(point)} · ${resultView({ status: point.status }).label}`"
              :aria-label="`${time(point)} · ${resultView({ status: point.status }).label}详情`"
              @click="emit('detail', point)"><i :class="point.status" /></button>
          </div>
        </div>
        <div class="inline actions">
          <button class="text-button" @click="emit('detail', record)">详情</button>
          <button v-if="home && accountsById.get(record.account_id)?.enabled && accountsById.get(record.account_id)?.probe_supported"
            class="text-button" :disabled="loading" @click="emit('probe', record.account_id, record.model)">去复测</button>
        </div>
      </article>
      <div v-if="pages > 1" class="inline pages"><button :disabled="pageNumber === 1" @click="pageNumber--">上一页</button>{{ pageNumber }} / {{ pages }}<button :disabled="pageNumber === pages" @click="pageNumber++">下一页</button></div>
      <div v-if="!visible.length" class="empty">没有匹配的记录 <button class="text-button" @click="clearFilters">清空筛选</button></div>
    </template>
    <div v-else-if="!loading" class="empty">{{ home ? '暂无探针记录' : '保留的记录中暂无报错' }}</div>
  </section>
</template>

<style scoped>
.quality { border: 0; overflow-wrap: anywhere; font-size: 13px }
.section-head { flex-wrap: wrap; gap: 8px }
.filters { display: grid; grid-template-columns: minmax(0, 2fr) repeat(2, minmax(0, 1fr)); gap: 8px }
.filters :is(input, select), .counts button { border: 0; background: var(--surface-alt); box-shadow: none }
.filters :is(input, select):not(:focus):hover { outline: 2px solid var(--primary); outline-offset: 2px }
.counts { margin: 12px 0; gap: 6px }
.counts button { display: inline-flex; align-items: center; gap: 6px; font-size: 12px; padding: 6px 10px }
.counts button[aria-pressed=true] { background: var(--tint); color: var(--primary); font-weight: 600 }
.counts button:hover, .text-button:hover { background: color-mix(in srgb, var(--primary) 12%, var(--surface)) }
.counts b { font-size: 14px; font-variant-numeric: tabular-nums }
i { display: block; border-radius: 50%; height: 7px; width: 7px; background: var(--muted) }
i.healthy { background: var(--primary) }
i.degraded { background: var(--warning) }
i.failed { background: var(--danger) }
i.inconclusive { background: transparent; box-shadow: inset 0 0 0 2px var(--muted) }
.entry { display: grid; grid-template-columns: minmax(0, 1.2fr) minmax(0, 1fr) minmax(156px, .75fr) 100px; align-items: center; padding: 10px; gap: 12px; border-radius: 8px }
.entry > * { min-width: 0 }
.entry:nth-of-type(odd) { background: var(--surface-alt) }
.entry:hover { background: color-mix(in srgb, var(--primary) 5%, var(--surface)) }
.badge { white-space: normal }
.reason { color: var(--danger) }
.actions { justify-content: flex-end; gap: 4px }
.trail { display: flex; flex-wrap: wrap }
.trail button { display: grid; place-items: center; border: 0; background: transparent; box-shadow: none; padding: 2px; min-height: 24px; width: 19px }
.trail i { width: 15px; height: 8px; border-radius: 3px }
.trail button:last-child i, .trail button:hover i { height: 14px }
@media (max-width: 800px) {
  .entry { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) }
}
@media (max-width: 540px) {
  .filters { grid-template-columns: repeat(2, minmax(0, 1fr)) }
  .filters input, .entry > :nth-child(-n+2) { grid-column: 1 / -1 }
  .entry { grid-template-columns: minmax(0, 1fr) auto; gap: 6px }
  .actions { max-width: 100px }
  .trail button { width: 12.5%; max-width: 19px }
  .trail i { width: 100% }
}
</style>
