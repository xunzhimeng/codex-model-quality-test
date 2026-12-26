<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import { request, type Account, type Catalog, type History, type HistoryDeleteResult, type Question, type TestRecord } from './api'
import { csvCell, runAccountQueue } from './queue'
import { availableKey, defaultKey, internalChannel, useModels } from './models'
import GroupTags from './GroupTags.vue'
import { showDialog } from './dialog'
import { resultView } from './result'
import MonitorPanel from './MonitorPanel.vue'
import ProbeDetails from './ProbeDetails.vue'
import AccountPicker from './AccountPicker.vue'
import AccountIdentity from './AccountIdentity.vue'
import QualityView from './QualityView.vue'
import { dashboardAccount, groupsFor, inGroup, matchesAccount } from './directory'

const tabs = [
  ['home', '降智中心', 'M3 12h4l3-8 4 16 3-8h4'],
  ['monitor', '定时监控', 'M3 4h18v13H3z M8 21h8 M12 17v4 M6 11h3l2-4 3 7 2-3h2'],
  ['errors', '最近报错', 'M12 3 2 21h20z M12 9v5 M12 17v.1'],
  ['new', '新建测试', 'M12 4v16 M4 12h16'],
  ['history', '测试记录', 'M3 4v6h6 M3 10a9 9 0 1 1 1 7 M12 7v6l3 2'],
  ['bank', '自定义题库', 'M3 4h7l2 2 2-2h7v15h-7l-2 2-2-2H3z M12 6v15'],
] as const
type Tab = typeof tabs[number][0]
const tab = ref<Tab>('home')
const catalog = ref<Catalog>({ accounts: [], keys: [], questions: [], bank_version: null, version: '' })
const listedAccounts = computed(() => catalog.value.accounts.map(dashboardAccount))
const directory = computed(() => new Map(listedAccounts.value.map(a => [a.id, a])))
const groups = computed(() => groupsFor(listedAccounts.value))
const records = ref<TestRecord[]>([]), evicted = ref(0), historyVersion = ref<number | null>(null)
const error = ref(''), notice = ref(''), loading = ref(false), historyError = ref('')
const mode = ref<'probe' | 'question'>('probe'), selectedAccounts = ref<string[]>([]), selectedQuestions = ref<string[]>([])
const key = ref<string | null>(), model = ref(''), effort = ref('medium'), concurrency = ref(2)
const retestModel = ref('')
const internalProbe = computed(() => mode.value === 'probe' && key.value === null)
const activeKey = computed(() => availableKey(catalog.value.keys, key.value))
const { models, modelsLoading, modelsError, loadModels: fetchModels } = useModels(() => activeKey.value, model)
async function loadModels(refresh = false) {
  await fetchModels(refresh)
  // 原模型不在当前 Key 目录时留空，避免把其他模型的测试当作复测
  if (mode.value === 'probe' && retestModel.value && !modelsLoading.value && !modelsError.value) {
    model.value = internalProbe.value || models.value.includes(retestModel.value) ? retestModel.value : ''
  }
}
function changeKey() {
  if (internalProbe.value) model.value = retestModel.value
  void loadModels()
}
function changeMode(next: 'probe' | 'question') {
  if (next === mode.value) return
  mode.value = next
  reconcileSelection()
  void loadModels()
}
const hasSiwcAccounts = computed(() => catalog.value.accounts.some(a => a.provider === 'openai' && a.authentication_kind === 'siwc'))
const selectedSiwcIds = computed(() => selectedAccounts.value.filter(id => directory.value.get(id)?.authentication_kind === 'siwc'))
const selectedHasSiwc = computed(() => selectedSiwcIds.value.length > 0)
function switchToProbeWithoutSiwc() {
  selectedAccounts.value = selectedAccounts.value.filter(id => directory.value.get(id)?.authentication_kind !== 'siwc')
  changeMode('probe')
}
const running = ref(false), stopping = ref(false), completed = ref(0), total = ref(0), batchId = ref('')
const current = ref<TestRecord | null>(null), dialog = ref<HTMLDialogElement | null>(null)
const customJson = ref(''), savedJson = ref(''), bankSaving = ref(false), bankVersion = ref<number | null>(null)
const historyDeleteDialog = ref<HTMLDialogElement | null>(null)
const historyDeleteError = ref(''), historyDeleteStale = ref(false)
const historyDeleteTarget = ref<{ id: string; name: string; email?: string | null; count: number; version: number | null } | null>(null)
const hiddenDialog = ref<HTMLDialogElement | null>(null)
const hiddenIds = ref<Set<string>>(), changingId = ref(''), hiddenSearch = ref('')
const hiddenLoading = ref(false), hiddenError = ref('')
const search = ref(''), groupId = ref(''), recordMode = ref(''), page = ref(1)
const pageSize = 12
const selectedQuestion = computed(() => catalog.value.questions.find(q => q.id === selectedQuestions.value[0]))
const planned = computed(() => selectedAccounts.value.length * (mode.value === 'probe' ? 1 : selectedQuestions.value.length))
const validModel = computed(() => internalProbe.value ? !!model.value.trim() : !!activeKey.value && models.value.includes(model.value) && !modelsLoading.value)
const displayedRecords = computed(() => {
  if (tab.value === 'new') return records.value.filter(r => r.batch_id === batchId.value)
  const query = search.value.trim().toLowerCase()
  return records.value.filter(r => {
    const account = directory.value.get(r.account_id)
    return (!recordMode.value || r.mode === recordMode.value) && inGroup(account, groupId.value)
      && (matchesAccount(account, query) || [r.account_id, r.account_name, r.model, r.question_title, resultView(r).label].some(text => text?.toLowerCase().includes(query)))
  })
})
const pageCount = computed(() => Math.max(1, Math.ceil(displayedRecords.value.length / pageSize)))
const pageRecords = computed(() => displayedRecords.value.slice((page.value - 1) * pageSize, page.value * pageSize))
watch([tab, search, groupId, recordMode, batchId], () => { page.value = 1 })
watch(pageCount, count => { page.value = Math.min(page.value, count) })
const historyAccounts = computed(() => {
  const options = new Map<string, { id: string; name: string; count: number }>()
  for (const record of records.value) {
    const existing = options.get(record.account_id)
    if (existing) existing.count++
    else options.set(record.account_id, { id: record.account_id, name: accountName(record.account_id, record.account_name), count: 1 })
  }
  return options
})
const hiddenAccounts = computed(() => {
  const query = hiddenSearch.value.trim().toLowerCase()
  if (!hiddenIds.value) return []
  return [...hiddenIds.value].map(id => ({ id, account: directory.value.get(id), name: historyAccounts.value.get(id)?.name || id }))
    .filter(({ id, account, name }) => !query || matchesAccount(account, query) || id.toLowerCase().includes(query) || name.toLowerCase().includes(query))
})
const comparison = computed(() => {
  const map = new Map<string, { id: string; name: string; correct: number; wrong: number; failed: number; pending: number; latency: number; count: number; probe: TestRecord | null }>()
  for (const r of displayedRecords.value) {
    let row = map.get(r.account_id)
    if (!row) {
      row = { id: r.account_id, name: accountName(r.account_id, r.account_name), correct: 0, wrong: 0, failed: 0, pending: 0, latency: 0, count: 0, probe: null }
      map.set(r.account_id, row)
    }
    if (r.mode === 'probe' && !row.probe) row.probe = r
    if (r.status === 'correct') row.correct++
    if (r.status === 'wrong') row.wrong++
    if (resultView(r).className === 'failed') row.failed++
    if (r.status === 'running') row.pending++
    if (r.latency_ms !== null) { row.latency += r.latency_ms; row.count++ }
  }
  return [...map.values()]
})
function accountName(id: string, historical: string) { return directory.value.get(id)?.name || historical || id }
function seconds(ms: number | null) { return ms === null ? '—' : `${(ms / 1000).toFixed(2)} s` }
function time(ms: number) { return new Date(ms).toLocaleString('zh-CN', { hour12: false }) }
function upsert(record: TestRecord) {
  const i = records.value.findIndex(r => r.id === record.id)
  if (i === -1) records.value.unshift(record)
  else records.value[i] = record
}
function adoptHistory(history: History) {
  records.value = [...history.records].reverse()
  evicted.value = history.evicted
  historyVersion.value = history.version ?? null
  historyError.value = ''
}
const historyLoading = ref(false)
const onDashboard = computed(() => tab.value === 'home' || tab.value === 'errors')
async function refreshHidden() {
  if (hiddenLoading.value || changingId.value) return
  hiddenLoading.value = true
  try {
    const result = await request<{ ids: string[] }>('hidden-accounts')
    if (!Array.isArray(result.ids)) throw new Error('隐藏名单读取失败，请刷新页面')
    hiddenIds.value = new Set(result.ids)
    hiddenError.value = ''
  } catch (e) { hiddenError.value = (e as Error).message }
  finally { hiddenLoading.value = false }
}
function manageHidden() {
  hiddenSearch.value = ''
  showDialog(hiddenDialog.value)
}
async function changeVisibility(id: string, hidden: boolean) {
  if (changingId.value || hiddenLoading.value) return
  changingId.value = id
  notice.value = ''; hiddenError.value = ''
  try {
    const result = await request<{ ids: string[] }>('hidden-accounts', { account_id: id, hidden })
    hiddenIds.value = new Set(result.ids)
    if (hidden) notice.value = '已从降智中心和最近报错隐藏，定时监控不受影响'
    else if (!hiddenIds.value.size) hiddenDialog.value?.close()
  } catch (e) { hiddenError.value = (e as Error).message }
  finally { changingId.value = '' }
}
const pageLoading = computed(() => loading.value || (onDashboard.value && hiddenLoading.value) || (historyLoading.value && ['home', 'history', 'errors'].includes(tab.value)))
let historyRequest = 0
async function refreshHistory() {
  const version = ++historyRequest
  historyLoading.value = true
  try {
    const history = await request<History>('history')
    if (version === historyRequest) adoptHistory(history)
  } catch (e) {
    if (version !== historyRequest) return
    historyError.value = `测试记录未刷新：${(e as Error).message}`
    return e as Error
  } finally {
    if (version === historyRequest) historyLoading.value = false
  }
}
async function showDetail(record: TestRecord) {
  current.value = record
  await nextTick()
  showDialog(dialog.value)
}
function openHistoryDelete(id: string) {
  if (pageLoading.value || running.value || historyError.value || historyDeleteTarget.value) return
  const account = historyAccounts.value.get(id)
  if (!account) return
  // 冻结当前账号的全部历史条数和版本，不根据搜索结果或跨组重复行计数
  historyDeleteTarget.value = { ...account, email: directory.value.get(id)?.email, version: historyVersion.value }
  historyDeleteError.value = ''; historyDeleteStale.value = false
  void nextTick(() => showDialog(historyDeleteDialog.value))
}
function closeHistoryDelete(force = false) {
  if (!force && (loading.value || running.value)) return
  historyDeleteDialog.value?.close()
  historyDeleteTarget.value = null
  historyDeleteError.value = ''
}
async function deleteHistory() {
  const target = historyDeleteTarget.value
  if (loading.value || running.value || historyDeleteStale.value || !target) return
  historyDeleteError.value = ''; loading.value = true
  try {
    const result = await request<HistoryDeleteResult>('history/delete', {
      account_id: target.id, expected_version: target.version,
    })
    adoptHistory(result.history)
    if (current.value?.account_id === target.id) current.value = null
    closeHistoryDelete(true)
    notice.value = `已清除 ${result.deleted} 条历史记录`
  } catch (e) {
    const failure = e as Error & { status?: number }
    if (failure.status === 409) {
      historyDeleteStale.value = true
      const refreshError = await refreshHistory()
      if (refreshError) { historyDeleteError.value = `历史已变化，刷新失败：${refreshError.message}`; return }
      historyDeleteError.value = '历史记录已变化，已刷新列表，请关闭后重新确认'
    } else historyDeleteError.value = failure.message
  } finally { loading.value = false }
}
function reconcileSelection() {
  selectedAccounts.value = selectedAccounts.value.filter(id => {
    const account = directory.value.get(id)
    return account?.enabled && (mode.value !== 'probe' || account.probe_supported)
  })
}
async function refreshCatalog() {
  const data = await request<Catalog>('catalog')
  const firstLoad = !catalog.value.version
  catalog.value = data
  // 刷新目录不能抹掉未保存的题库，也不能把新版本号套给旧草稿
  if (customJson.value === savedJson.value) {
    savedJson.value = customJson.value = JSON.stringify(data.questions.filter(q => q.id.startsWith('custom_')), null, 2)
    bankVersion.value = data.bank_version
  }
  reconcileSelection()
  const ids = data.questions.map(q => q.id)
  selectedQuestions.value = firstLoad ? ids : selectedQuestions.value.filter(id => ids.includes(id))
  if (key.value === undefined) key.value = defaultKey(data.keys)
  if (groupId.value && groupId.value !== 'ungrouped' && !groups.value.some(g => g.id === groupId.value)) groupId.value = ''
}
async function reload() {
  if (loading.value || running.value || bankSaving.value) return
  error.value = ''; loading.value = true
  // 账号和 Key 就绪即可使用测试表单，历史记录不阻塞模型目录
  if (onDashboard.value) void refreshHidden()
  if (tab.value !== 'monitor' && tab.value !== 'bank') void refreshHistory()
  try {
    await refreshCatalog()
    if (tab.value === 'home' || tab.value === 'new') void loadModels(true)
  } catch (e) { error.value = `账号目录未刷新：${(e as Error).message}` }
  finally { loading.value = false }
}
function navigate(next: Tab) {
  if (running.value || bankSaving.value || tab.value === next) return
  notice.value = ''; tab.value = next
  if (!catalog.value.version && !loading.value) { void reload(); return }
  if (onDashboard.value) void refreshHidden()
  if (next === 'new') {
    if (!loading.value) void loadModels()
  } else if (next !== 'bank' && next !== 'monitor' && !historyLoading.value) {
    void refreshHistory()
  }
}
function prepareProbe(id: string, requestedModel?: string) {
  if (loading.value && id) return
  mode.value = 'probe'
  retestModel.value = requestedModel || ''
  if (requestedModel) model.value = requestedModel
  selectedAccounts.value = id ? [id] : []
  reconcileSelection()
  navigate('new')
  if (id && !selectedAccounts.value.length) error.value = '该账号已移除或不支持探针，请重新选择'
}
async function run() {
  if (loading.value || running.value) return
  error.value = ''; notice.value = ''
  if (!selectedAccounts.value.length || !model.value.trim()) { error.value = '请选择账号与模型'; return }
  if (!validModel.value || !planned.value) { error.value = '请选择客户端Key、可见模型及测试题目'; return }
  const ids = new Set(selectedAccounts.value)
  const accounts = catalog.value.accounts.filter(a => ids.has(a.id))
  if (accounts.length !== ids.size || accounts.some(a => !a.enabled || (mode.value === 'probe' && !a.probe_supported))) { error.value = '选中账号不支持当前测试，请重新选择'; return }
  const tasks = mode.value === 'probe' ? [null] : [...selectedQuestions.value]
  const settings = { mode: mode.value, model: model.value.trim(), effort: mode.value === 'probe' ? 'default' : effort.value, client_key_id: key.value }
  batchId.value = crypto.randomUUID(); const id = batchId.value; total.value = accounts.length * tasks.length; completed.value = 0
  let interruptedAccounts = 0
  // 开始前发出的历史读取不能覆盖本批次已返回的结果
  historyRequest++; historyLoading.value = false
  running.value = true; stopping.value = false
  try {
    await runAccountQueue(accounts, tasks, Math.max(1, Math.min(4, concurrency.value)), async (account: Account, question: string | null) => {
      const operation = crypto.randomUUID()
      try {
        const result = await request<{ record: TestRecord }>('run', { id: operation, batch_id: id, account_id: account.id, ...settings, question_id: question })
        upsert(result.record)
        if (result.record.status === 'running') {
          interruptedAccounts++; error.value = `${account.name}：测试结果未确认，请刷新历史，可重新发起测试`
          return false
        }
      } catch (e) {
        interruptedAccounts++; error.value = `${account.name}：${(e as Error).message}，操作ID ${operation}，未重新提交测试`
        return false
      } finally { completed.value++ }
    }, () => stopping.value)
    notice.value = stopping.value ? '已停止后续任务，已发送的请求不撤回' : interruptedAccounts ? `本批次已结束，已处理 ${completed.value} / ${total.value} 项，异常账号已跳过后续题目` : `本批次已完成 ${completed.value} 项测试`
  } catch (e) { error.value = (e as Error).message } finally { running.value = false }
  const runError = error.value
  await reload()
  if (runError) error.value = [runError, error.value].filter(Boolean).join(' · ')
}
async function saveBank() {
  bankSaving.value = true; error.value = ''; notice.value = ''
  try {
    const questions: Question[] = JSON.parse(customJson.value)
    if (!Array.isArray(questions)) throw new Error('题库须为JSON数组')
    await request('questions', { questions, expected_version: bankVersion.value })
    savedJson.value = customJson.value
    await refreshCatalog(); notice.value = '自定义题库已保存'
  } catch (e) { error.value = (e as Error).message } finally { bankSaving.value = false }
}
function download(format: 'json' | 'csv') {
  const list = displayedRecords.value
  let content: string
  if (format === 'json') content = JSON.stringify({ exported_at: new Date().toISOString(), records: list }, null, 2)
  else {
    const headers = ['时间', '批次', '账号', '模式', '题目', '模型', '思考强度', '结果', '耗时毫秒', '回答', '标准答案', '详情']
    const rows = list.map(r => [time(r.started_at_ms), r.batch_id, accountName(r.account_id, r.account_name), r.mode, r.question_title, r.model, r.effort, resultView(r).label, r.latency_ms, r.answer, r.expected, r.detail])
    content = '\uFEFF' + [headers, ...rows].map(row => row.map(csvCell).join(',')).join('\r\n')
  }
  const url = URL.createObjectURL(new Blob([content], { type: format === 'json' ? 'application/json' : 'text/csv;charset=utf-8' }))
  const a = document.createElement('a'); a.href = url; a.download = `model-quality-${Date.now()}.${format}`; a.click(); setTimeout(() => URL.revokeObjectURL(url), 1000)
}
onMounted(reload)
</script>

<template>
  <main>
    <div class="toolbar">
      <nav class="tabs" aria-label="测试页面">
        <button v-for="[id, title, path] in tabs" :key="id" :class="{ active: tab === id }" :aria-current="tab === id ? 'page' : undefined" :disabled="running || bankSaving" @click="navigate(id)">
          <svg aria-hidden="true" viewBox="0 0 24 24"><path :d="path" /></svg>{{ title }}
        </button>
      </nav>
      <button v-if="tab !== 'monitor'" class="refresh" :class="{ 'is-loading': pageLoading }" :aria-label="pageLoading ? '正在加载' : '刷新'" title="刷新" :disabled="pageLoading || running || bankSaving" @click="reload">
        <svg aria-hidden="true" viewBox="0 0 24 24"><path d="M21 4v6h-6 M21 10a9 9 0 1 0-1 7" /></svg>{{ pageLoading ? '正在加载' : '刷新' }}
      </button>
    </div>
    <div v-if="error" class="alert error" role="alert">{{ error }}</div>
    <div v-if="historyError && tab !== 'monitor' && tab !== 'bank'" class="alert error" role="alert">{{ historyError }}</div>
    <div v-if="notice && tab !== 'monitor'" class="alert success" role="status">{{ notice }}</div>
    <div v-if="onDashboard && hiddenError" class="alert error" role="alert">{{ hiddenError }}</div>
    <p v-if="onDashboard && !hiddenIds && hiddenLoading" class="empty" role="status">正在加载</p>
    <QualityView v-if="hiddenIds && (tab === 'home' || tab === 'errors')" :key="tab" :page="tab" :accounts="catalog.accounts" :records="records" :loading="pageLoading"
      :hidden-ids="hiddenIds" :changing-id="changingId" :actions-disabled="!!historyError || !!hiddenError"
      @hide="changeVisibility($event, true)" @manage-hidden="manageHidden" @clear="openHistoryDelete"
      @detail="showDetail" @probe="prepareProbe" @monitor="navigate('monitor')" />
    <MonitorPanel v-else-if="tab === 'monitor'" :accounts="catalog.accounts" :keys="catalog.keys" :questions="catalog.questions" :catalog-loading="loading" @refresh="reload" @detail="showDetail" />
    <section v-else-if="tab === 'bank'" class="panel">
      <div class="section-head">
        <strong>自定义题库</strong>
        <div class="inline">
          <button v-if="savedJson !== customJson" :disabled="bankSaving || loading" @click="customJson = savedJson; reload()">放弃修改</button>
          <button class="primary" :disabled="bankSaving || loading || !catalog.version" @click="saveBank">{{ bankSaving ? '正在保存' : '保存题库' }}</button>
        </div>
      </div>
      <details><summary>格式示例与限制</summary><div class="help">最多30道，ID以 custom_ 开头，题库连同消息封装不能超过60 KiB<pre>[{"id":"custom_sum","title":"加法","category":"数学","prompt":"17加28，只输出整数","answer":"45"}]</pre></div></details>
      <label class="editor-label">题库 JSON<textarea v-model="customJson" :disabled="bankSaving || loading" spellcheck="false" rows="16" /></label>
    </section>
    <section v-else-if="tab === 'new'" class="panel">
      <div class="section-head">
        <nav class="segments" aria-label="测试类型">
          <button :class="{ active: mode === 'probe' }" :aria-pressed="mode === 'probe'" :disabled="running || (mode === 'question' && selectedHasSiwc)" :title="mode === 'question' && selectedHasSiwc ? '已选 SIWC 账号不支持门票探针（仅支持 OpenAI OAuth），取消选择 SIWC 后可切换' : undefined" @click="changeMode('probe')">探针测试（仅 OAuth）</button>
          <button :class="{ active: mode === 'question' }" :aria-pressed="mode === 'question'" :disabled="running" @click="changeMode('question')">题目测试（支持 OAuth / SIWC）</button>
        </nav>
        <details><summary>测试说明</summary>
          <div class="help">
            <template v-if="mode === 'probe'">仅适用于 OpenAI OAuth，令牌须在宿主刷新；SIWC 账号走官方 Responses API，无 Codex turn-state 门票，请使用题目测试<br>首轮门票加路由 Cookie 续接，返回不同门票标记为疑似降级，不代表官方质量判定<br>仅重试临时故障，含初次最多3次，总计最多90秒，每次最多30秒<br>探针模型使用实际上游名称，绑定 Key 时按 Key 限定账号和模型范围</template>
            <template v-else>支持 OpenAI OAuth 与 SIWC 等账号通过宿主 /v1/responses 执行推理质量检测<br>严格比较标准答案，仅忽略首尾空白和包裹整个答案的 Markdown 标记<br>调用失败不计为答错，单次答错不等于账号降级<br>题目测试通过宿主Key权限、租约与计费链，不自动重试</template>
            <br>不同账号可并行，同账号串行，关闭页面后停止发送后续任务
          </div>
        </details>
      </div>
      <div v-if="mode === 'probe' && hasSiwcAccounts" class="alert siwc-hint" role="note">
        <span>门票探针仅支持 OpenAI OAuth 账号；SIWC 账号走官方 Responses API（无 Codex 门票），请使用题目测试。</span>
        <button type="button" class="text-button" :disabled="running" @click="changeMode('question')">切到题目测试</button>
      </div>
      <div v-else-if="mode === 'question' && selectedHasSiwc" class="alert siwc-hint" role="note">
        <span>已选 {{ selectedSiwcIds.length }} 个 SIWC 账号：支持题目测试，不支持门票探针（仅 Codex OAuth）。</span>
        <button type="button" class="text-button" :disabled="running" @click="switchToProbeWithoutSiwc">取消 SIWC 并切换探针</button>
      </div>
      <fieldset :disabled="running || loading">
        <div class="form-grid run-settings">
          <label>客户端 Key<select v-model="key" aria-label="客户端Key" @change="changeKey">
            <option v-if="mode === 'probe'" :value="null">{{ internalChannel }}</option>
            <option v-else disabled :value="null">请选择 Key</option>
            <option v-if="key && activeKey === undefined" disabled :value="key">原 Key 不可用，请重新选择</option>
            <option v-for="k in catalog.keys.filter(k => k.enabled)" :key="k.id" :value="k.id">{{ k.name || k.id }}</option>
          </select></label>
          <label v-if="internalProbe">模型<input v-model="model" aria-label="模型" placeholder="输入实际上游模型名" @input="retestModel = ''"></label>
          <label v-else>模型<select v-model="model" aria-label="模型" :disabled="modelsLoading || !models.length" @change="retestModel = ''">
            <option v-if="retestModel && !model && models.length" value="" disabled>请选择模型</option>
            <option v-if="!models.length" :value="modelsError ? model : ''">{{ modelsLoading ? '加载中' : modelsError ? '加载失败' : key ? '暂无可见模型' : '请先选择 Key' }}</option>
            <option v-for="name in models" :key="name" :value="name">{{ name }}</option></select>
            <small v-if="mode === 'probe' && retestModel && !model && !modelsLoading && !modelsError" role="alert">当前 Key 看不到 {{ retestModel }}，请切换 Key 或另选模型</small>
            <small v-if="modelsError" role="alert">{{ modelsError }} <button class="text-button" type="button" @click="loadModels(true)">重试</button></small>
          </label>
          <label v-if="mode === 'question'">思考强度<select v-model="effort"><option value="default">默认</option><option value="low">低</option><option value="medium">中</option><option value="high">高</option><option value="xhigh">极高</option><option value="max">最高</option></select></label>
          <label>并行账号数<select v-model="concurrency"><option v-for="n in 4" :key="n" :value="n">{{ n }}</option></select></label>
        </div>
        <p v-if="internalProbe" class="muted field-hint">通过宿主指定账号，请填写实际上游模型名</p>
        <p v-else-if="mode === 'probe'" class="muted field-hint">未配置代理时服务器直连，已配置代理时固定使用账号代理，失败不回退直连</p>
        <p v-else class="muted field-hint">题目测试会使用所选 Key 的额度</p>
        <AccountPicker v-model="selectedAccounts" :accounts="catalog.accounts" :mode="mode" />
        <template v-if="mode === 'question'">
          <div class="selection-header"><strong>测试题目 <span class="muted">已选 {{ selectedQuestions.length }} / {{ catalog.questions.length }}</span></strong>
            <div class="inline"><button type="button" @click="selectedQuestions = catalog.questions.map(q => q.id)">全选题目</button><button type="button" @click="selectedQuestions = []">清空题目</button></div>
          </div>
          <div class="question-list"><label v-for="q in catalog.questions" :key="q.id" class="choice"><input v-model="selectedQuestions" type="checkbox" :value="q.id"><span>{{ q.title }}<small>{{ q.category }}</small></span></label></div>
          <details v-if="selectedQuestion" class="question-preview"><summary>查看首道所选题目</summary><pre>{{ selectedQuestion.prompt }}</pre><span class="muted">标准答案 {{ selectedQuestion.answer }}</span></details>
        </template>
      </fieldset>
      <div class="runbar">
        <span class="num" aria-live="polite">{{ running ? `已完成 ${completed} / ${total}` : `${selectedAccounts.length} 个账号 · ${planned} 项测试` }}</span>
        <button v-if="running" :disabled="stopping" @click="stopping = true">{{ stopping ? '等待进行中的任务结束' : '停止后续任务' }}</button>
        <button v-else class="primary" :disabled="loading || !planned || !validModel" @click="run">{{ mode === 'probe' ? '开始探针' : '开始测试' }}</button>
      </div>
    </section>
    <section v-if="tab === 'history' || (tab === 'new' && batchId)" class="panel">
      <div class="section-head">
        <strong>{{ tab === 'history' ? '测试记录' : '本批次结果' }} <span class="muted">{{ displayedRecords.length }} 条</span></strong>
        <div class="inline"><button :disabled="!displayedRecords.length" @click="download('json')">导出 JSON</button><button :disabled="!displayedRecords.length" @click="download('csv')">导出 CSV</button></div>
      </div>
      <template v-if="tab === 'history'">
        <div class="record-filters">
          <input v-model="search" type="search" aria-label="搜索测试记录" placeholder="搜索账号、模型、题目或结果">
          <select v-model="groupId" aria-label="记录分组"><option value="">全部分组</option><option value="ungrouped">未分组</option><option v-for="g in groups" :key="g.id" :value="g.id">{{ g.name }}</option></select>
          <select v-model="recordMode" aria-label="记录类型"><option value="">全部类型</option><option value="probe">探针测试</option><option value="question">题目测试</option></select>
        </div>
        <GroupTags v-model="groupId" :groups="groups" />
        <p class="muted">最多保留100条，容量不足时移出最早的已完成记录{{ evicted ? `，累计移出 ${evicted} 条` : '' }}</p>
      </template>
      <details v-if="comparison.length" class="comparison">
        <summary>账号对比 · {{ comparison.length }} 个账号</summary>
        <div class="table-wrap"><table><thead><tr><th>账号</th><th>答对 / 已评分</th><th>正确率</th><th>调用失败</th><th>未确认</th><th>平均耗时</th><th>最近探针</th></tr></thead>
          <tbody><tr v-for="row in comparison" :key="row.id">
            <td><AccountIdentity :account="directory.get(row.id)" :fallback="row.name" /></td>
            <td data-label="答对 / 已评分">{{ row.correct }} / {{ row.correct + row.wrong }}</td>
            <td data-label="正确率">{{ row.correct + row.wrong ? `${Math.round(row.correct / (row.correct + row.wrong) * 100)}%` : '—' }}</td>
            <td data-label="调用失败">{{ row.failed }}</td><td data-label="未确认">{{ row.pending }}</td>
            <td data-label="平均耗时">{{ row.count ? seconds(row.latency / row.count) : '—' }}</td>
            <td data-label="最近探针"><template v-if="row.probe"><span class="badge" :class="resultView(row.probe).className">{{ resultView(row.probe).label }}</span><small v-if="resultView(row.probe).attempts">{{ resultView(row.probe).attempts }}</small></template><template v-else>—</template></td>
          </tr></tbody>
        </table></div>
      </details>
      <div v-if="pageRecords.length" class="record-head" aria-hidden="true">
        <span>账号</span>
        <span>项目与模型</span>
        <span>结果</span>
        <span>时间与耗时</span>
        <span>操作</span>
      </div>
      <div v-for="r in pageRecords" :key="r.id" class="record-line">
        <div>
          <AccountIdentity :account="directory.get(r.account_id)" :fallback="r.account_name || r.account_id" />
          <small v-if="!directory.has(r.account_id)" class="muted">ID：{{ r.account_id }}</small>
        </div>
        <div><span class="record-title">{{ r.question_title ? (r.metrics.source === 'scheduled' ? `定时巡检 · ${r.question_title}` : r.question_title) : (r.metrics.source === 'scheduled' ? '定时探针' : '门票探针') }}</span><small>{{ r.model }}{{ r.mode === 'question' ? ` · ${r.effort}` : '' }}</small></div>
        <div><span class="badge" :class="resultView(r).className">{{ resultView(r).label }}</span><small v-if="resultView(r).attempts">{{ resultView(r).attempts }}</small></div>
        <div class="muted record-time">{{ time(r.started_at_ms) }}<small>{{ seconds(r.latency_ms) }}</small></div>
        <div class="record-actions">
          <button class="text-button" @click="showDetail(r)">详情</button>
          <button v-if="tab === 'history'" class="text-button clear-history" :aria-label="`清空历史：${r.account_id}`" :disabled="pageLoading || running || !!historyError" @click="openHistoryDelete(r.account_id)">清空历史</button>
        </div>
      </div>
      <p v-if="!displayedRecords.length" class="empty">{{ pageLoading ? '正在加载' : records.length && tab === 'history' ? '没有匹配的测试记录' : '暂无测试结果' }}</p>
      <div v-if="pageCount > 1" class="inline pages"><button :disabled="page === 1" @click="page--">上一页</button>{{ page }} / {{ pageCount }}<button :disabled="page === pageCount" @click="page++">下一页</button></div>
    </section>
    <dialog v-if="hiddenIds && onDashboard" ref="hiddenDialog" class="dialog hidden-dialog" aria-labelledby="hidden-title" @cancel="changingId && $event.preventDefault()">
      <div class="section-head"><strong id="hidden-title">已隐藏账号 · {{ hiddenIds.size }}</strong><button :disabled="!!changingId" @click="hiddenDialog?.close()">关闭</button></div>
      <p class="muted">仅从降智中心和最近报错隐藏，不影响定时监控和测试记录</p>
      <input v-model="hiddenSearch" type="search" aria-label="搜索已隐藏账号" placeholder="搜索账号、邮箱或 ID">
      <div v-if="hiddenError" class="alert error" role="alert">{{ hiddenError }}</div>
      <div class="hidden-list">
        <div v-for="item in hiddenAccounts" :key="item.id">
          <div><AccountIdentity :account="item.account" :fallback="item.name" /><small class="muted">ID：{{ item.id }}</small></div>
          <button class="text-button" :disabled="!!changingId || hiddenLoading" :aria-label="`恢复账号 ${item.id}`" @click="changeVisibility(item.id, false)">{{ changingId === item.id ? '恢复中' : '恢复' }}</button>
        </div>
        <p v-if="!hiddenAccounts.length && !hiddenError" class="empty">{{ hiddenLoading ? '正在加载' : hiddenIds.size ? '没有匹配的账号' : '暂无隐藏账号' }}</p>
      </div>
    </dialog>
    <dialog ref="historyDeleteDialog" class="dialog history-delete" aria-labelledby="history-delete-title" aria-describedby="history-delete-description" @close="historyDeleteTarget = null" @cancel="loading && $event.preventDefault()">
      <template v-if="historyDeleteTarget">
        <div class="section-head"><strong id="history-delete-title">清空账号历史</strong><button :disabled="loading" @click="closeHistoryDelete()">关闭</button></div>
        <strong>{{ historyDeleteTarget.name }}</strong>
        <div v-if="historyDeleteTarget.email && historyDeleteTarget.email !== historyDeleteTarget.name" class="muted">{{ historyDeleteTarget.email }}</div>
        <p class="muted">ID：{{ historyDeleteTarget.id }}</p>
        <p id="history-delete-description">确认清空该账号全部 {{ historyDeleteTarget.count }} 条测试记录？包括筛选外的探针和题目记录，清空后不可恢复</p>
        <p class="muted">保留宿主账号、题库、监控任务和执行次数</p>
        <div v-if="historyDeleteError" class="alert error" role="alert">{{ historyDeleteError }}</div>
        <div class="runbar"><button :disabled="loading" @click="closeHistoryDelete()">取消</button><button class="danger" :disabled="loading || historyDeleteStale" @click="deleteHistory">{{ loading ? '清空中' : historyDeleteStale ? '请重新确认' : '确认清空' }}</button></div>
      </template>
    </dialog>
    <dialog ref="dialog" class="dialog" aria-labelledby="detail-title" @close="current = null">
      <template v-if="current">
        <div class="section-head"><strong id="detail-title">测试详情</strong><button @click="dialog?.close()">关闭</button></div>
        <AccountIdentity :account="directory.get(current.account_id)" :fallback="current.account_name || current.account_id" />
        <p class="dialog-meta">{{ current.model }} · {{ time(current.started_at_ms) }} · {{ seconds(current.latency_ms) }}</p>
        <p class="dialog-result"><span class="badge" :class="resultView(current).className">{{ resultView(current).label }}</span> {{ current.detail }}</p>
        <template v-if="current.prompt"><h4>测试题目</h4><pre>{{ current.prompt }}</pre><h4>模型回答</h4><pre>{{ current.answer || '暂无完整回答' }}</pre><p>标准答案 {{ current.expected }}</p></template>
        <ProbeDetails v-if="current.mode === 'probe'" :metrics="current.metrics" />
        <details><summary>原始执行指标</summary><p class="muted">操作ID {{ current.id }}</p><pre>{{ JSON.stringify(current.metrics, null, 2) }}</pre></details>
      </template>
    </dialog>
  </main>
</template>
