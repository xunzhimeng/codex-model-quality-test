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
      <div class="control-bar">
        <div class="inline counts" role="group" aria-label="按结果筛选">
          <button v-for="item in counts" :key="item.state" :class="item.state ? `state-${item.state}` : 'state-all'" :aria-pressed="status === item.state"
            @click="status = item.state">
            <i v-if="item.state" :class="item.state" /><span>{{ item.label }}</span> <b>{{ item.count }}</b>
          </button>
        </div>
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
      </div>
      <div v-if="pageRows.length" class="entry-head" aria-hidden="true">
        <span>账号</span>
        <span>模型与时间</span>
        <span>{{ home ? '结果与近期趋势' : '报错与原因' }}</span>
        <span>操作</span>
      </div>
      <article v-for="{ record, sourceLabel, result, reason, trail } in pageRows" :key="record.id" class="entry">
        <AccountIdentity :account="accountsById.get(record.account_id)" :fallback="record.account_name || record.account_id" />
        <div class="entry-model">
          <strong>{{ record.model }}</strong>
          <small class="num">{{ sourceLabel }} · {{ time(record) }}</small>
        </div>
        <div class="entry-result">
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
            class="text-button retest-btn" :disabled="loading" @click="emit('probe', record.account_id, record.model)">去复测</button>
        </div>
      </article>
      <div v-if="pages > 1" class="inline pages"><button :disabled="pageNumber === 1" @click="pageNumber--">上一页</button>{{ pageNumber }} / {{ pages }}<button :disabled="pageNumber === pages" @click="pageNumber++">下一页</button></div>
      <div v-if="!visible.length" class="empty">没有匹配的记录 <button class="text-button" @click="clearFilters">清空筛选</button></div>
    </template>
    <div v-else-if="!loading" class="empty">{{ home ? '暂无探针记录' : '保留的记录中暂无报错' }}</div>
  </section>
</template>

<style scoped>
.quality { border: 0; overflow-wrap: anywhere; font-size: 13px; }
.section-head { flex-wrap: wrap; gap: 8px; }
.control-bar {
  display: grid;
  gap: 10px;
  padding: 10px 12px;
  margin-bottom: 12px;
  border-radius: 11px;
  background: var(--surface-sunken);
}
.counts { gap: 6px; }
.counts button {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12.5px;
  padding: 5px 11px;
  min-height: 32px;
  background: var(--surface);
  color: var(--text-secondary);
  border-radius: 8px;
}
.counts button:hover { background: var(--surface-hover); color: var(--text); }
.counts button[aria-pressed=true] {
  background: var(--tint);
  color: var(--primary);
  font-weight: 600;
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--primary) 30%, transparent);
}
.counts button.state-degraded[aria-pressed=true] {
  background: var(--warning-bg);
  color: var(--warning);
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--warning) 35%, transparent);
}
.counts button.state-failed[aria-pressed=true] {
  background: var(--danger-bg);
  color: var(--danger);
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--danger) 35%, transparent);
}
.counts button.state-inconclusive[aria-pressed=true] {
  background: var(--neutral-bg);
  color: var(--text);
  box-shadow: inset 0 0 0 1px var(--border);
}
.counts b { font-size: 14px; font-weight: 650; font-variant-numeric: tabular-nums; }
.filters { display: grid; grid-template-columns: minmax(0, 2fr) repeat(2, minmax(0, 1fr)); gap: 8px; }
.filters :is(input, select) { background-color: var(--surface); }
i { display: block; flex: none; border-radius: 50%; height: 7px; width: 7px; background: var(--muted); }
i.healthy { background: var(--primary); }
i.degraded { background: var(--warning); }
i.failed { background: var(--danger); }
i.inconclusive { background: transparent; box-shadow: inset 0 0 0 2px var(--muted); }
.entry-head {
  display: grid;
  grid-template-columns: minmax(0, 1.3fr) minmax(0, 1.05fr) minmax(170px, 0.85fr) 114px;
  gap: 12px;
  padding: 7px 12px;
  font-size: 12px;
  font-weight: 550;
  color: var(--muted);
  background: var(--surface-sunken);
  border-radius: 8px;
}
.entry-head > :last-child { text-align: right; }
.entry {
  display: grid;
  grid-template-columns: minmax(0, 1.3fr) minmax(0, 1.05fr) minmax(170px, 0.85fr) 114px;
  align-items: center;
  padding: 11px 12px;
  gap: 12px;
  border-bottom: 1px solid var(--border-subtle);
  transition: background-color 120ms ease;
}
.entry > * { min-width: 0; }
.entry:hover { background: var(--surface-subtle); }
.entry:has(.badge.degraded) { box-shadow: inset 3px 0 0 var(--warning); }
.entry:has(.badge.failed) { box-shadow: inset 3px 0 0 var(--danger); }
.entry:has(.badge.healthy) { box-shadow: inset 3px 0 0 color-mix(in srgb, var(--primary) 55%, transparent); }
.entry-model strong { display: block; font-size: 13px; font-weight: 600; color: var(--text); }
.entry-result { display: grid; gap: 4px; justify-items: start; }
.badge { white-space: normal; }
.reason { color: var(--danger); font-weight: 500; }
.actions { justify-content: flex-end; gap: 4px; flex-wrap: nowrap; }
.retest-btn { background: var(--tint); font-weight: 550; }
.retest-btn:hover:not(:disabled) { background: var(--tint-strong); }
.trail { display: flex; width: 100%; align-items: flex-end; gap: 2px; margin-top: 2px; }
.trail button {
  display: inline-flex;
  border: 0;
  background: transparent;
  box-shadow: none;
  padding: 2px;
  min-height: 22px;
  width: 18px;
  border-radius: 4px;
}
.trail button:hover { background: var(--surface-alt); }
.trail i { width: 13px; height: 8px; border-radius: 3px; transition: height 120ms ease; }
.trail button:last-child i, .trail button:hover i { height: 14px; }
@media (max-width: 800px) {
  .entry-head { display: none; }
  .entry { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: 8px 12px; padding: 11px 10px; }
  .actions { justify-content: flex-start; flex-wrap: wrap; }
}
@media (max-width: 540px) {
  .control-bar { padding: 8px; gap: 8px; }
  .counts button { padding: 5px 9px; font-size: 12px; }
  .filters { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .filters input { grid-column: 1 / -1; }
  .entry { grid-template-columns: minmax(0, 1fr) auto; gap: 6px 8px; padding: 10px 8px; }
  .entry > :first-child { grid-column: 1; grid-row: 1; }
  .actions { grid-column: 2; grid-row: 1; align-self: start; justify-content: flex-end; flex-wrap: wrap; max-width: 132px; }
  .entry-model, .entry-result { grid-column: 1 / -1; }
  .trail button { width: min(24px, calc((100% - 14px) / 8)); min-height: 28px; }
  .trail i { width: 100%; }
}
</style>
