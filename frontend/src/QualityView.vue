<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import AccountIdentity from './AccountIdentity.vue'
import GroupTags from './GroupTags.vue'
import type { Account, TestRecord } from './api'
import { dashboardAccount, groupsFor, inGroup, matchesAccount } from './directory'
import GroupSummary from './GroupSummary.vue'
import { matchesQuality, qualityGroups, qualityResult, qualityRows, qualityStates, sources, stateLabel, type QualityPage } from './quality'

const props = defineProps<{
  page: QualityPage; accounts: Account[]; records: TestRecord[]; loading: boolean
  hiddenIds: ReadonlySet<string>; changingId: string; actionsDisabled: boolean
}>()
const emit = defineEmits<{
  detail: [record: TestRecord]; probe: [accountId: string, model?: string]; monitor: []
  hide: [accountId: string]; clear: [accountId: string]; manageHidden: []
}>()
const query = ref(''), group = ref(''), source = ref(''), status = ref('')
const home = computed(() => props.page === 'home')
const accounts = computed(() => props.accounts.filter(account => !props.hiddenIds.has(account.id)).map(dashboardAccount))
const records = computed(() => props.records.filter(record => !props.hiddenIds.has(record.account_id)))
// 只有题目测试的账号仍显示为未测，但有历史可清空
const historyIds = computed(() => new Set(records.value.map(record => record.account_id)))
const actionsLocked = computed(() => props.loading || props.actionsDisabled || !!props.changingId)
function fallbackName(id: string, name?: string) { return name && name !== id ? `${name} · ${id}` : id }
const groups = computed(() => groupsFor(accounts.value))
const byGroup = ref(true)
const grouped = computed(() => home.value && byGroup.value)
const rows = computed(() => qualityRows(props.page, records.value, accounts.value))
const matching = computed(() => rows.value.filter(row =>
  (!source.value || row.source === source.value) && inGroup(row.account, group.value)
  && (matchesQuality(row, query.value) || matchesAccount(row.account, query.value))))
const counts = computed(() => {
  const states = new Set(qualityStates(props.page))
  for (const row of matching.value) states.add(row.result.state)
  if (status.value) states.add(status.value)
  return ['', ...states].map(state => {
    const items = state ? matching.value.filter(row => row.result.state === state) : matching.value
    return { state, label: state ? stateLabel(state) : '全部',
      count: grouped.value ? new Set(items.map(row => row.id)).size : items.length }
  })
})
const visible = computed(() => matching.value.filter(row => !status.value || row.result.state === status.value))
const buckets = computed(() => grouped.value ? qualityGroups(visible.value, group.value) : [])
const pageNumber = ref(1)
const pageSize = 12
const pages = computed(() => Math.max(1, Math.ceil((grouped.value ? buckets.value.length : visible.value.length) / pageSize)))
const start = computed(() => (pageNumber.value - 1) * pageSize)
const pageRows = computed(() => visible.value.slice(start.value, start.value + pageSize))
// 分组和组内成员独立分页，一个大组不能挤掉其余分组的统计
const memberPages = ref(new Map<string, number>())
const pageGroups = computed(() => buckets.value.slice(start.value, start.value + pageSize).map(bucket => {
  const count = Math.ceil(bucket.total / pageSize)
  const page = Math.min(memberPages.value.get(bucket.id) || 1, count)
  return { ...bucket, count, page, rows: bucket.rows.slice((page - 1) * pageSize, page * pageSize) }
}))
watch([query, group, source, status, grouped, () => props.page], () => {
  pageNumber.value = 1
  memberPages.value.clear()
})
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
      <div v-if="home" class="segments view-switch" role="group" aria-label="探针视图">
        <button :class="{ active: grouped }" :aria-pressed="grouped" @click="byGroup = true">按分组</button>
        <button :class="{ active: !grouped }" :aria-pressed="!grouped" @click="byGroup = false">按账号</button>
      </div>
      <strong v-else>最近报错</strong>
      <span v-if="loading" class="muted" role="status">正在加载</span>
      <span v-if="!home" class="muted">仅统计插件保留的调用失败和未取得判定记录</span>
      <div class="inline">
        <button class="text-button" aria-haspopup="dialog" @click="emit('manageHidden')">已隐藏 {{ hiddenIds.size }}</button>
        <template v-if="home && (rows.length || !loading)">
          <button class="text-button" @click="emit('monitor')">查看监控</button>
          <button class="primary" :disabled="loading && !accounts.length" @click="emit('probe', '')">新建探针</button>
        </template>
      </div>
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
        <GroupTags v-model="group" :groups="groups" />
      </div>
      <div v-if="grouped" class="group-cards">
        <details v-for="bucket in pageGroups" :key="bucket.id" class="bucket" :open="pageGroups.length === 1 || !!query || !!status">
          <GroupSummary :name="bucket.name" :total="bucket.total" :degraded="bucket.degraded" :quota="bucket.quota" :untested="bucket.untested" />
          <div class="member-grid">
            <article v-for="member in bucket.rows" :key="member.id" class="member">
              <div class="member-head">
                <AccountIdentity :account="member.account" :fallback="fallbackName(member.id, member.probes[0]?.record.account_name)" />
                <button v-if="member.account?.enabled && member.account.probe_supported" class="text-button retest-btn"
                  :disabled="loading" @click="emit('probe', member.id)">新建探针</button>
              </div>
              <span v-if="!member.probes.length" class="muted">未测</span>
              <button v-for="{ record, result, sourceLabel } in member.probes" :key="record.id" class="model-detail"
                @click="emit('detail', record)">
                <span>{{ record.model }}<small class="num">{{ sourceLabel }} · {{ time(record) }}</small></span>
                <span class="badge" :class="result.className">{{ result.label }}</span>
              </button>
              <div class="inline actions">
                <button v-if="member.account" class="text-button" :disabled="actionsLocked"
                  :aria-label="`隐藏账号 ${member.id}`" @click="emit('hide', member.id)">{{ changingId === member.id ? '隐藏中' : '隐藏' }}</button>
                <button v-if="historyIds.has(member.id)" class="danger" :disabled="actionsLocked"
                  :aria-label="`清空历史：${member.id}`" @click="emit('clear', member.id)">清空历史</button>
              </div>
            </article>
          </div>
          <div v-if="bucket.count > 1" class="inline pages">
            <button :disabled="bucket.page === 1" @click="memberPages.set(bucket.id, bucket.page - 1)">上一页</button>
            {{ bucket.page }} / {{ bucket.count }}
            <button :disabled="bucket.page === bucket.count" @click="memberPages.set(bucket.id, bucket.page + 1)">下一页</button>
          </div>
        </details>
      </div>
      <template v-else>
        <div v-if="pageRows.length" class="entry-head" aria-hidden="true">
          <span>账号</span>
          <span>模型与时间</span>
          <span>{{ home ? '结果与近期趋势' : '报错与原因' }}</span>
          <span>操作</span>
        </div>
        <article v-for="row in pageRows" :key="row.record?.id ?? `untested:${row.id}`" class="entry">
          <AccountIdentity :account="row.account" :fallback="fallbackName(row.id, row.record?.account_name)" />
          <div class="entry-model">
            <strong>{{ row.record?.model || '—' }}</strong>
            <small v-if="row.record" class="num">{{ row.sourceLabel }} · {{ time(row.record) }}</small>
          </div>
          <div class="entry-result">
            <span class="badge" :class="row.record ? row.result.className : ''">{{ row.result.label }}</span>
            <div v-if="row.trail.length > 1" class="trail" role="group" aria-label="近期探针，从左到右由旧到新">
              <button v-for="point in row.trail" :key="point.id"
                :title="`${time(point)} · ${qualityResult(point).label}`"
                :aria-label="`${time(point)} · ${qualityResult(point).label}详情`"
                @click="emit('detail', point)"><i :class="qualityResult(point).state" /></button>
            </div>
          </div>
          <div class="inline actions">
            <button v-if="row.record" class="text-button" @click="emit('detail', row.record)">详情</button>
            <button v-if="home && row.account?.enabled && row.account.probe_supported"
              class="text-button retest-btn" :disabled="loading" @click="emit('probe', row.id, row.record?.model)">{{ row.record ? '去复测' : '新建探针' }}</button>
            <button v-if="row.account" class="text-button" :disabled="actionsLocked"
              :aria-label="`隐藏账号 ${row.id}`" @click="emit('hide', row.id)">{{ changingId === row.id ? '隐藏中' : '隐藏' }}</button>
            <button v-if="historyIds.has(row.id)" class="danger" :disabled="actionsLocked"
              :aria-label="`清空历史：${row.id}`" @click="emit('clear', row.id)">清空历史</button>
          </div>
        </article>
      </template>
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
@media (min-width: 1360px) {
  .control-bar { grid-template-columns: auto minmax(460px, 1fr); align-items: center; }
}
.group-tags { grid-column: 1 / -1; }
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
  grid-template-columns: minmax(0, 1.3fr) minmax(0, 1.05fr) minmax(170px, 0.85fr) 206px;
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
  grid-template-columns: minmax(0, 1.3fr) minmax(0, 1.05fr) minmax(170px, 0.85fr) 206px;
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
.member-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 320px), 1fr)); gap: 8px; margin-top: 6px; }
.member { min-width: 0; padding: 10px; border-radius: 8px; background: var(--surface-subtle); }
.member-head, .model-detail { display: flex; justify-content: space-between; gap: 8px; }
.member-head { align-items: flex-start; margin-bottom: 6px; }
.member-head .text-button { flex: none; }
.model-detail { width: 100%; text-align: left; background: var(--surface); padding: 6px 8px; font-weight: 500; white-space: normal; }
.model-detail + .model-detail { margin-top: 4px; }
.model-detail > span { min-width: 0; }
.model-detail .badge { max-width: 44%; flex: none; }
.model-detail:hover { background: var(--surface-hover); }
i.quota_exhausted { background: var(--danger); }
.counts button.state-quota_exhausted[aria-pressed=true] { background: var(--danger-bg); color: var(--danger); }
.actions { justify-content: flex-end; gap: 4px; }
.actions button { padding: 4px 5px; min-height: 28px; white-space: nowrap; }
.member .actions { margin-top: 6px; }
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
