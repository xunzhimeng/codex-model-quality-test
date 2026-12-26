<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import { request, type Account, type AccountGroup, type Key, type Question, type TestRecord } from './api'
import { isQuotaFailure, resultView } from './result'
import { availableKey, defaultKey, internalChannel, useModels } from './models'
import { dashboardAccount, groupMembers, groupsFor, inGroup, isDashboardGroup, matchesAccount, otherMembers } from './directory'
import GroupSummary from './GroupSummary.vue'
import GroupTags from './GroupTags.vue'
import { showDialog } from './dialog'
import AccountIdentity from './AccountIdentity.vue'
import AccountPicker from './AccountPicker.vue'
type MonitorMode = 'probe' | 'question'
interface Settings {
  scheduled: boolean; auto_disable: boolean; interval_minutes: number; model: string; client_key_id: string | null
  account_ids: string[]; group_ids?: string[]; excluded_account_ids?: string[]; daily_max: number
  quiet_hours: { start: string; end: string } | null; degradation_policy: 'confirm' | 'immediate'
  confirmation_delay_seconds: number; idle_backoff: boolean
  mode?: MonitorMode; question_id?: string | null; effort?: string | null
  quota_recheck?: boolean; allow_busy_probe?: boolean
}
interface DraftSettings {
  scheduled: boolean; auto_disable: boolean; interval_minutes: number; model: string; client_key_id: string | null
  account_ids: string[]; group_ids: string[]; excluded_account_ids: string[]; daily_max: number
  quiet_hours: { start: string; end: string } | null; degradation_policy: 'confirm' | 'immediate'
  confirmation_delay_seconds: number; idle_backoff: boolean
  mode: MonitorMode; question_id: string | null; effort: string
  quota_recheck?: boolean; allow_busy_probe?: boolean
}
interface Status { next_due_ms: number; streak: number; last_status: string; last_checked_ms: number | null; action: string; action_detail: string; paused: boolean; total_runs: number; daily_runs: number; confirm_due_ms: number | null; idle_deferred_since_ms?: number | null; idle_backoff_level?: number; quota_wait?: { since_ms: number } | null; last_result?: TestRecord | null }
interface State { probe_version: number; generation: string; settings: Settings; accounts: Record<string, Status>; last_tick_ms: number | null; last_error: string | null; group_error?: string | null; paused: boolean; control_revision: number }
interface Task { id: string; name: string; state: State; availability: Record<string, { status: string; next_allowed_ms: number | null }>; total_runs: number; daily_runs: number }
interface Snapshot { tasks: Task[]; defaults: Settings; total_runs: number; daily_runs: number; timezone: string; now_ms: number; control_revision: number }
const props = withDefaults(defineProps<{ accounts: Account[]; keys: Key[]; questions?: Question[]; catalogLoading: boolean }>(), { questions: () => [] })
const snapshot = ref<Snapshot | null>(null), busy = ref(false), error = ref(''), notice = ref('')
const dialog = ref<HTMLDialogElement | null>(null), refreshButton = ref<HTMLButtonElement | null>(null), editorOpen = ref(false), editingId = ref<string | null>(null), editGeneration = ref<string | null>(null)
const deleteDialog = ref<HTMLDialogElement | null>(null), deleteOpen = ref(false), deletingTask = ref<Task | null>(null), deleteError = ref('')
const emit = defineEmits<{ detail: [record: TestRecord]; refresh: [] }>()
const settings = ref<DraftSettings | null>(null), taskName = ref(''), editorError = ref('')
const effortLabels: Record<string, string> = { default: '默认', low: '低', medium: '中', high: '高', xhigh: '极高', max: '最高' }
const questionTitles = computed(() => new Map(props.questions.map(q => [q.id, q.title])))
function taskMode(value?: { mode?: MonitorMode }): MonitorMode { return value?.mode === 'question' ? 'question' : 'probe' }
function questionLabel(id?: string | null) { return id ? (questionTitles.value.get(id) || id) : '未选题目' }
function effortLabel(value?: string | null) { return effortLabels[value || 'default'] || value || '默认' }
const byGroup = ref(false), groups = ref<AccountGroup[] | null>(null), groupLoadError = ref('')
const groupSearch = ref(''), memberSearch = ref('')
const groupModeButton = ref<HTMLButtonElement | null>(null)
let groupRequest = 0
const limit = 50
const search = ref('')
const statuses = ['全部', '运行中', '已暂停', '未启用', '同步异常'] as const
const selectedStatus = ref<typeof statuses[number]>('全部')
let previousFocus: HTMLElement | null = null
const quietEnabled = computed({ get: () => !!settings.value?.quiet_hours, set: enabled => { if (settings.value) settings.value.quiet_hours = enabled ? { start: '23:00', end: '07:00' } : null } })
const activeKey = computed(() => availableKey(props.keys, settings.value?.client_key_id))
const { models, modelsLoading, modelsError, loadModels } = useModels(() => activeKey.value, computed({ get: () => settings.value?.model || '', set: value => { if (settings.value) settings.value.model = value } }))
function changeKey() {
  if (settings.value?.client_key_id === null) settings.value.model = ''
  void loadModels()
}
const accountsById = computed(() => new Map(props.accounts.map(account => [account.id, account])))
const dashboard = computed(() => new Map(props.accounts.map(account => [account.id, dashboardAccount(account)])))
const keyNames = computed(() => new Map(props.keys.map(key => [key.id, key.name || '未命名'])))
const groupedView = ref(true)
const directoryGroups = computed(() => new Map(groupsFor(props.accounts).map(group => [group.id, group])))
const missingGroupIds = computed<string[]>(previous => {
  const ids = snapshot.value?.tasks.flatMap(task => task.state.settings.group_ids || []) || []
  const missing = [...new Set(ids)].filter(id => !directoryGroups.value.has(id)).sort()
  // 暂停、继续等操作也会返回任务快照，名称范围不变时无需再次补查
  return previous && previous.length === missing.length && previous.every((id, i) => id === missing[i]) ? previous : missing
})
const nameRefresh = ref(0)
// 空组不在账号目录中，名称补查独立于编辑弹窗的最新可选范围，不阻塞任务操作
const extraGroups = ref(new Map<string, AccountGroup>())
const nameError = ref('')
watch([missingGroupIds, nameRefresh], async ([ids], _, onCleanup) => {
  nameError.value = ''
  if (!ids.length) return
  let stale = false
  onCleanup(() => { stale = true })
  try {
    const result = await request<{ groups: AccountGroup[] }>('monitor/groups')
    if (!stale) extraGroups.value = new Map(result.groups.map(group => [group.id, group]))
  } catch (e) {
    if (!stale) { extraGroups.value.clear(); nameError.value = (e as Error).message }
  }
})
function taskGroupInfo(id: string) {
  return directoryGroups.value.get(id) || extraGroups.value.get(id) || { id, name: id, enabled: true }
}
function groupName(id: string) {
  const group = taskGroupInfo(id)
  return group.name + (group.enabled ? '' : '（已停用）')
}
const taskGroup = ref(''), memberGroup = ref('')
const taskFilters = computed(() => {
  const ids = new Set<string>()
  let ungrouped = false
  for (const { state: { settings } } of snapshot.value?.tasks || []) {
    if (settings.group_ids?.length) {
      for (const id of settings.group_ids) ids.add(id)
    } else {
      for (const id of settings.account_ids) {
        const account = dashboard.value.get(id)
        if (account && !account.groups.length) ungrouped = true
        for (const group of account?.groups || []) ids.add(group.id)
      }
    }
  }
  const groups = [...ids].map(taskGroupInfo).filter(isDashboardGroup)
  return { groups: groups.sort((a, b) => a.name.localeCompare(b.name, 'zh-CN')), ungrouped }
})
watch(taskFilters, ({ groups, ungrouped }) => {
  if (taskGroup.value === 'ungrouped' ? !ungrouped : !groups.some(g => g.id === taskGroup.value)) taskGroup.value = ''
})
const statusCounts = computed(() => {
  const tasks = snapshot.value?.tasks || []
  const counts = { 全部: tasks.length, 运行中: 0, 已暂停: 0, 未启用: 0, 同步异常: 0 }
  for (const task of tasks) counts[taskStatus(task)]++
  return counts
})
const visibleTasks = computed(() => {
  const query = search.value.trim().toLowerCase()
  return (snapshot.value?.tasks || []).filter(task => {
    if (selectedStatus.value !== '全部' && selectedStatus.value !== taskStatus(task)) return false
    const { model, account_ids, group_ids } = task.state.settings
    const group = taskGroup.value
    if (group && !(group_ids?.length ? group_ids.includes(group) : account_ids.some(id => inGroup(dashboard.value.get(id), group)))) return false
    if (!query || `${task.name} ${model}`.toLowerCase().includes(query)) return true
    if (group_ids?.some(id => (!group || id === group) && isDashboardGroup(taskGroupInfo(id)) && groupName(id).toLowerCase().includes(query))) return true
    return account_ids.some(id => {
      const account = dashboard.value.get(id)
      if (!inGroup(account, group)) return false
      return account ? matchesAccount(account, query) : id.toLowerCase().includes(query)
    })
  }).map(task => ({ task, sections: accountSections(task) }))
})
const editedTask = computed(() => snapshot.value?.tasks.find(task => task.id === editingId.value))
const staleEditor = computed(() => editingId.value !== null && (!editedTask.value || editedTask.value.state.generation !== editGeneration.value))
// 同步结果只用于展示，编辑和快捷启停都不能把它写回成固定账号
function copySettings(value: Settings, dynamic = !!value.group_ids?.length): DraftSettings {
  const mode = taskMode(value)
  return {
    ...value,
    mode,
    question_id: mode === 'question' ? (value.question_id ?? null) : null,
    effort: mode === 'question' ? (value.effort || 'medium') : 'default',
    auto_disable: mode === 'question' ? false : Boolean(value.auto_disable),
    quota_recheck: mode === 'question' ? false : value.quota_recheck,
    allow_busy_probe: mode === 'question' ? false : value.allow_busy_probe,
    idle_backoff: Boolean(value.idle_backoff),
    quiet_hours: value.quiet_hours ? { ...value.quiet_hours } : null,
    account_ids: dynamic ? [] : [...value.account_ids],
    group_ids: dynamic ? [...value.group_ids || []] : [],
    excluded_account_ids: dynamic ? [...value.excluded_account_ids || []] : [],
  }
}
function payloadSettings(value: Settings, dynamic: boolean): Settings {
  const copy = copySettings(value, dynamic)
  if (copy.mode === 'probe') {
    const { question_id: _q, effort: _e, ...rest } = copy
    return rest
  }
  return copy
}
function selectMonitorMode(next: MonitorMode) {
  const value = settings.value
  if (!value || value.mode === next) return
  value.mode = next
  editorError.value = ''
  if (next === 'question') {
    value.auto_disable = false
    value.quota_recheck = false
    value.allow_busy_probe = false
    if (!value.question_id) value.question_id = props.questions[0]?.id ?? null
    if (!value.effort || value.effort === 'default') value.effort = 'medium'
    if (value.client_key_id === null) {
      value.client_key_id = defaultKey(props.keys) ?? props.keys.find(k => k.enabled)?.id ?? ''
      void loadModels()
    }
  } else {
    value.question_id = null
    value.effort = 'default'
    if (value.client_key_id === '') {
      value.client_key_id = defaultKey(props.keys)
      void loadModels()
    }
    value.account_ids = value.account_ids.filter(id => {
      const account = accountsById.value.get(id)
      return !account || account.authentication_kind !== 'siwc'
    })
  }
}
function retryGroups() {
  groupModeButton.value?.focus()
  return selectMode(true)
}
async function selectMode(dynamic: boolean) {
  const version = ++groupRequest
  byGroup.value = dynamic
  groups.value = null; groupLoadError.value = ''; groupSearch.value = ''; memberSearch.value = ''
  if (!dynamic) return
  try {
    const result = await request<{ groups: AccountGroup[] }>('monitor/groups')
    if (version === groupRequest) groups.value = result.groups
  } catch (e) {
    if (version === groupRequest) groupLoadError.value = (e as Error).message
  }
}
const selectedGroups = computed(() => new Set(settings.value?.group_ids))
const excluded = computed(() => new Set(settings.value?.excluded_account_ids))
const groupsById = computed(() => new Map(groups.value?.map(group => [group.id, group])))
const activeGroups = computed(() => new Set([...selectedGroups.value].filter(id => groupsById.value.get(id)?.enabled)))
const groupOptions = computed(() => {
  const options = new Map(groupsById.value)
  const query = groupSearch.value.trim().toLowerCase()
  for (const id of selectedGroups.value) {
    if (!options.has(id)) options.set(id, { id, name: id, enabled: false })
  }
  return [...options.values()].filter(group => (!group.enabled && selectedGroups.value.has(group.id))
    || `${group.name} ${group.id}`.toLowerCase().includes(query))
})
const members = computed(() => {
  const active = activeGroups.value
  const isQuestion = settings.value?.mode === 'question'
  const ids = new Set<string>()
  for (const account of accountsById.value.values()) {
    const allowedKind = isQuestion
      ? (account.authentication_kind === 'oauth' || account.authentication_kind === 'siwc')
      : account.authentication_kind === 'oauth'
    if (account.enabled && account.provider === 'openai' && allowedKind
      && account.groups.some(g => g.enabled && active.has(g.id))) ids.add(account.id)
  }
  return ids
})
const previewCount = computed(() => [...members.value].filter(id => !excluded.value.has(id)).length)
const memberGroups = computed(() => (groups.value || []).filter(group => activeGroups.value.has(group.id)))
watch(memberGroups, items => {
  if (!items.some(group => group.id === memberGroup.value)) memberGroup.value = ''
})
const exclusionOptions = computed(() => {
  // 离组、已停用或不再出现在目录的账号仍可取消排除
  const ids = new Set([...members.value, ...excluded.value])
  const query = memberSearch.value.trim().toLowerCase()
  return [...ids].filter(id => {
    const account = accountsById.value.get(id)
    return inGroup(account, memberGroup.value) && (matchesAccount(account, query) || id.toLowerCase().includes(query))
  })
})
const groupIssue = computed(() => {
  if (!byGroup.value || !groups.value) return ''
  if (!selectedGroups.value.size) return '请至少选择一个启用的分组'
  if (selectedGroups.value.size > limit || excluded.value.size > limit) return `分组和排除账号各最多选择 ${limit} 个`
  if (activeGroups.value.size !== selectedGroups.value.size) return '请取消勾选已停用或已移除的分组'
  if (previewCount.value > limit) return `监控账号超过 ${limit} 个，请减少分组或排除部分账号`
  return ''
})
const groupBlocked = computed(() => byGroup.value && (!groups.value || !!groupIssue.value))
function time(value: number | null | undefined) { return value ? new Date(value).toLocaleString('zh-CN', { hour12: false, timeZone: snapshot.value?.timezone || 'Asia/Shanghai' }) : '—' }
function accountResult(status?: Status) {
  return resultView(status?.last_result || { status: status?.quota_wait ? 'quota_exhausted' : status?.last_status || '' })
}
function accountSections(task: Task) {
  const { account_ids, group_ids } = task.state.settings
  const group = taskGroup.value
  const rows = [...new Set(account_ids)].filter(id => inGroup(dashboard.value.get(id), group)).map(id => {
    const status = task.state.accounts[id], record = status?.last_result
    const quota = !!status?.quota_wait || isQuotaFailure(record || { status: status?.last_status || '' })
    const degraded = !quota && (record?.status || status?.last_status) === 'degraded'
    return { id, account: accountsById.value.get(id), status, record, result: accountResult(status), availability: task.availability[id], degraded, quota }
  })
  if (!groupedView.value) return [{ id: 'accounts', name: '账号详情', rows, degraded: 0, quota: 0 }]
  const buckets = groupMembers(rows, group_ids).filter(bucket => !group || group === 'ungrouped' || bucket.id === `group:${group}`)
  if (!group_ids?.length) return buckets
  // 动态任务只展示选定分组，已离组的上次同步成员仍可切至「按账号」操作
  const remaining = new Map<string, string>()
  for (const id of group_ids) {
    if (group && group !== id) continue
    if (isDashboardGroup(taskGroupInfo(id))) remaining.set(`group:${id}`, groupName(id))
    else if (group_ids.length === 1) remaining.set(otherMembers, otherMembers)
  }
  const sections = buckets.filter(bucket => remaining.delete(bucket.id) || bucket.id === otherMembers)
  for (const [id, name] of remaining) {
    sections.push({ id, name, rows: [], degraded: 0, quota: 0 })
  }
  return sections
}
function actionLabel(action: string) { return ({ pending: '停用待确认', disabled: '已自动停用', unconfirmed: '停用未确认' } as Record<string, string>)[action] || '—' }
function taskStatus(task: Task) {
  if (!task.state.settings.scheduled) return '未启用'
  if (task.state.paused) return '已暂停'
  return task.state.group_error ? '同步异常' : '运行中'
}
function failure(e: unknown) {
  const message = (e as Error).message
  return /变化|冲突|代次|版本|conflict|generation|revision/i.test(message) ? `${message}，请刷新状态并重载任务后重试` : message
}
function refreshAll() {
  emit('refresh')
  return load()
}
async function load() {
  if (busy.value) return
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor')
    nameRefresh.value++
  }
  catch (e) { error.value = failure(e) } finally { busy.value = false }
}
function needsChannel(task: Task) {
  return task.state.probe_version < 3 && task.state.settings.client_key_id === null
}
function adopt(task: Task | null) {
  if (!snapshot.value) return
  editingId.value = task?.id || null; editGeneration.value = task?.state.generation || null
  taskName.value = task?.name || ''; settings.value = copySettings(task?.state.settings || snapshot.value.defaults)
  if (!task) settings.value.client_key_id = defaultKey(props.keys)
  else if (needsChannel(task)) settings.value.client_key_id = ''
  editorError.value = ''
  void selectMode(!!settings.value.group_ids.length)
}
async function openEditor(task: Task | null, event: Event) {
  if (busy.value || !snapshot.value) return
  previousFocus = event.currentTarget as HTMLElement
  adopt(task); editorOpen.value = true
  await nextTick()
  showDialog(dialog.value)
  void loadModels()
}
function restoreFocus() {
  if (!previousFocus || busy.value || editorOpen.value || deleteOpen.value) return
  if (previousFocus.isConnected && !previousFocus.matches(':disabled')) previousFocus.focus()
  else refreshButton.value?.focus()
  previousFocus = null
}
async function editorClosed() {
  editorOpen.value = false
  groupRequest++
  await nextTick()
  restoreFocus()
}
watch(busy, async value => { if (!value && !editorOpen.value) { await nextTick(); restoreFocus() } })
async function reloadTask() {
  if (busy.value) return
  busy.value = true; editorError.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor')
    const task = snapshot.value.tasks.find(item => item.id === editingId.value)
    if (editingId.value !== null && !task) { editorError.value = '任务已不存在，请关闭后刷新列表'; return }
    adopt(task || null)
    await loadModels(true)
  } catch (e) { editorError.value = failure(e) } finally { busy.value = false }
}
async function save() {
  const value = settings.value
  if (busy.value || !value) return
  editorError.value = ''
  if (!taskName.value.trim()) { editorError.value = '请输入任务名称'; return }
  if (staleEditor.value) { editorError.value = '任务设置已变化，请重载任务后再保存'; return }
  if (!Number.isInteger(value.daily_max) || value.daily_max < 1 || value.daily_max > 1440) { editorError.value = '每日每账号上限须为1至1440的整数'; return }
  if (!Number.isInteger(value.interval_minutes) || value.interval_minutes < 5 || value.interval_minutes > 1440) { editorError.value = '测试间隔须为5至1440的整数分钟'; return }
  if (!Number.isInteger(value.confirmation_delay_seconds) || value.confirmation_delay_seconds < 1 || value.confirmation_delay_seconds > 86400) { editorError.value = '复测等待须为1至86400的整数秒'; return }
  if (groupBlocked.value) return
  if (!byGroup.value && value.account_ids.length > limit) { editorError.value = `每个任务最多选择${limit}个账号`; return }
  if (modelsLoading.value) { editorError.value = '模型目录正在加载，请稍后保存'; return }
  if (value.mode === 'question') {
    if (!activeKey.value) { editorError.value = '问答巡检须选择可用的客户端 Key'; return }
    if (!value.question_id || (props.questions.length > 0 && !props.questions.some(q => q.id === value.question_id))) {
      editorError.value = '请选择有效的巡检题目'
      return
    }
  } else if (activeKey.value === undefined) {
    editorError.value = '原 Key 不可用，请重新选择通道'
    return
  }
  if (!value.model.trim() || (activeKey.value && !models.value.includes(value.model))) { editorError.value = '请填写或选择有效模型'; return }
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor', { task_id: editingId.value, name: taskName.value.trim(), settings: payloadSettings(value, byGroup.value), expected_generation: editGeneration.value })
    notice.value = '已保存，复测命中清零'
    dialog.value?.close()
  } catch (e) { editorError.value = failure(e) } finally { busy.value = false }
}
async function openDelete(task: Task, event: Event) {
  if (busy.value) return
  previousFocus = event.currentTarget as HTMLElement
  // 固定用户确认时看到的版本，刷新或其他页面变更后由后端拒绝陈旧删除。
  deletingTask.value = task; deleteError.value = ''; deleteOpen.value = true
  await nextTick()
  showDialog(deleteDialog.value)
}
async function deleteClosed() {
  deleteOpen.value = false; deletingTask.value = null
  await nextTick(); restoreFocus()
}
async function deleteTask() {
  const task = deletingTask.value
  if (busy.value || !task) return
  busy.value = true; deleteError.value = ''; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor/delete', { task_id: task.id, expected_generation: task.state.generation, expected_control_revision: task.state.control_revision })
    notice.value = '任务已删除'
    deleteDialog.value?.close()
  } catch (e) { deleteError.value = (e as Error).message } finally { busy.value = false }
}
async function toggleScheduled(task: Task) {
  if (busy.value) return
  const dynamic = !!task.state.settings.group_ids?.length
  const value = copySettings(task.state.settings, dynamic)
  if (!value.scheduled && needsChannel(task)) { error.value = '请先编辑旧任务，选择探针通道后再启用'; return }
  if (!value.scheduled && value.mode === 'question') {
    if (!availableKey(props.keys, value.client_key_id)) {
      error.value = '问答巡检须绑定可用 Key，请编辑任务后再启用'
      return
    }
    if (!value.question_id) {
      error.value = '问答巡检缺少题目，请编辑任务选择题目后再启用'
      return
    }
  } else if (value.client_key_id === undefined || (!value.scheduled && availableKey(props.keys, value.client_key_id) === undefined)) {
    error.value = '原 Key 不可用，请编辑任务并重新选择通道'
    return
  }
  value.scheduled = !value.scheduled
  if (!value.scheduled) value.auto_disable = false
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor', { task_id: task.id, name: task.name, settings: payloadSettings(value, dynamic), expected_generation: task.state.generation })
    notice.value = value.scheduled ? `任务已启用${task.state.paused ? '，仍为暂停状态' : ''}` : '任务已关闭，自动停用已关闭'
  } catch (e) { error.value = failure(e) } finally { busy.value = false }
}
async function control(paused: boolean, task: Task | null = null, accountId: string | null = null) {
  if (busy.value || !snapshot.value) return
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor/control', { task_id: task?.id || null, account_id: accountId, paused, expected_generation: task?.state.generation || '', expected_control_revision: task?.state.control_revision ?? snapshot.value.control_revision })
    notice.value = paused ? '已暂停，复测命中清零' : '已继续'
  } catch (e) { error.value = failure(e) } finally { busy.value = false }
}
onMounted(load)
</script>

<template>
  <section class="panel monitor">
    <div class="section-head monitor-head">
      <strong>定时探针与自动停用 <span v-if="snapshot" class="muted">{{ snapshot.tasks.length }} / 10 个任务</span></strong>
      <div class="inline monitor-toolbar">
        <button ref="refreshButton" :disabled="busy" @click="refreshAll">刷新状态</button>
        <div class="inline batch-controls">
          <button :disabled="busy || !snapshot?.tasks.length" @click="control(true)">暂停全部</button>
          <button :disabled="busy || !snapshot?.tasks.length" @click="control(false)">继续全部</button>
        </div>
        <button class="primary" :disabled="busy || catalogLoading || !snapshot || snapshot.tasks.length >= 10" @click="openEditor(null, $event)">创建任务</button>
      </div>
    </div>
    <div v-if="error" role="alert" class="alert error">{{ error }}</div>
    <div class="monitor-summary muted"><span v-if="snapshot" class="num">累计 {{ snapshot.total_runs }} · 今日 {{ snapshot.daily_runs }} · 北京时间</span><span v-if="notice" role="status">{{ notice }}</span></div>
    <p v-if="!snapshot" class="empty">{{ busy ? '正在加载任务' : '未加载监控状态，请刷新重试' }}</p>
    <p v-else-if="!snapshot.tasks.length" class="empty">暂无监控任务</p>
    <div v-else class="monitor-task-list">
      <div class="inline filters">
        <div class="segments status-segments" role="group" aria-label="按任务状态筛选">
          <button v-for="status in statuses" v-show="status !== '同步异常' || statusCounts[status] || selectedStatus === status" :key="status"
            :class="{ active: selectedStatus === status, 'is-alert': status === '同步异常' }"
            :aria-pressed="selectedStatus === status" @click="selectedStatus = status">{{ status }} {{ statusCounts[status] }}</button>
        </div>
        <div class="segments view-switch" role="group" aria-label="监控展示方式">
          <button type="button" :class="{ active: groupedView }" :aria-pressed="groupedView" @click="groupedView = true">按分组</button>
          <button type="button" :class="{ active: !groupedView }" :aria-pressed="!groupedView" @click="groupedView = false">按账号</button>
        </div>
        <input v-model="search" type="search" aria-label="搜索任务、模型、账号或分组" placeholder="搜索任务、模型、账号或分组">
      </div>
      <GroupTags v-if="taskFilters.groups.length || taskFilters.ungrouped" v-model="taskGroup" :groups="taskFilters.groups" :ungrouped="taskFilters.ungrouped" />
      <p v-if="nameError" role="alert" class="alert warning">部分分组名称加载失败，暂用 ID 显示：{{ nameError }}</p>
      <p v-if="!visibleTasks.length" class="empty">暂无匹配的任务 <button class="text-button" @click="search = ''; taskGroup = ''; selectedStatus = '全部'">清除筛选</button></p>
      <article v-for="{ task, sections } in visibleTasks" :key="task.id" class="monitor-task">
        <div class="section-head task-head">
          <div class="inline task-title-group">
            <strong>{{ task.name }}</strong>
            <span class="badge" :class="{ healthy: taskStatus(task) === '运行中', failed: taskStatus(task) === '同步异常' }">{{ taskStatus(task) }}</span>
            <span class="badge" :class="{ 'mode-question': taskMode(task.state.settings) === 'question' }">{{ taskMode(task.state.settings) === 'question' ? '问答巡检' : '门票探针' }}</span>
            <span v-if="taskMode(task.state.settings) === 'probe'" class="badge" :class="{ degraded: task.state.settings.auto_disable }">{{ task.state.settings.auto_disable ? '自动停用' : '仅监测' }}</span>
          </div>
          <div class="inline task-actions">
            <div class="inline task-ops">
              <button :disabled="busy || catalogLoading" :aria-label="'编辑任务 ' + task.name" @click="openEditor(task, $event)">编辑</button>
              <button :disabled="busy || !task.state.settings.scheduled" :aria-label="(task.state.paused ? '继续任务 ' : '暂停任务 ') + task.name" @click="control(!task.state.paused, task)">{{ task.state.paused ? '继续' : '暂停' }}</button>
              <button :disabled="busy" :aria-label="(task.state.settings.scheduled ? '关闭任务 ' : '启用任务 ') + task.name" @click="toggleScheduled(task)">{{ task.state.settings.scheduled ? '关闭任务' : '启用任务' }}</button>
            </div>
            <button class="danger task-delete" :disabled="busy" :aria-label="'删除任务 ' + task.name" @click="openDelete(task, $event)">删除</button>
          </div>
        </div>
        <div class="inline muted task-info num">
          <span class="task-model">{{ task.state.settings.model || '未选模型' }}</span>
          <template v-if="taskMode(task.state.settings) === 'question'">
            <span>题目：{{ questionLabel(task.state.settings.question_id) }}</span>
            <span>思考强度：{{ effortLabel(task.state.settings.effort) }}</span>
          </template>
          <span v-if="needsChannel(task)">请编辑任务选择探针通道</span>
          <span v-else-if="task.state.settings.client_key_id === null">{{ internalChannel }}</span>
          <span v-else>任务 Key：{{ keyNames.get(task.state.settings.client_key_id) || (catalogLoading ? '加载中' : '名称不可用') }}</span>
          <span v-if="task.state.settings.group_ids?.length">按分组 · {{ task.state.settings.group_ids.length }} 个分组 · 上次同步 {{ task.state.settings.account_ids.length }} 个账号</span>
          <span v-else>固定账号 · {{ task.state.settings.account_ids.length }} 个账号</span>
          <span>每 {{ task.state.settings.interval_minutes }} 分钟{{ task.state.settings.idle_backoff ? `（空闲最高 ${task.state.settings.interval_minutes * 8} 分钟）` : '' }}</span>
          <span>日限 {{ task.state.settings.daily_max }} 次/账号</span>
          <span>累计 {{ task.total_runs }} / 今日 {{ task.daily_runs }}</span>
          <span>检查 {{ time(task.state.last_tick_ms) }}</span>
        </div>
        <div v-if="task.state.group_error" role="alert" class="alert warning">{{ task.state.group_error }}</div>
        <div v-if="task.state.last_error && task.state.last_error !== task.state.group_error" role="alert" class="alert warning">{{ task.state.last_error }}</div>
        <p v-if="!sections.length" class="muted">尚未配置监控账号</p>
        <div :class="{ 'group-cards': groupedView }">
        <details v-for="section in sections" :key="section.id" :open="!groupedView || !!taskGroup || !!search || (visibleTasks.length === 1 && sections.length === 1)">
          <GroupSummary v-if="groupedView" :name="section.name" :total="section.rows.length" :degraded="section.degraded" :quota="section.quota" />
          <summary v-else>账号详情（{{ section.rows.length }}）</summary>
          <ul v-if="section.rows.length" class="monitor-accounts" :class="{ grouped: groupedView }">
            <li v-for="{ id, account, status, availability, record, result } in section.rows" :key="id">
              <div class="identity">
                <AccountIdentity :account="dashboard.get(id)" :fallback="id" />
                <small class="num">累计 {{ status?.total_runs || 0 }} / 今日 {{ status?.daily_runs || 0 }}</small>
              </div>
              <div class="account-col">
                <button v-if="record" class="text-button result-link"
                  :aria-label="`${account?.name || id} 的测试详情：${result.label}`" @click="emit('detail', record)">
                  <span class="badge" :class="result.className">{{ result.label }}</span>详情
                </button>
                <span v-else class="badge" :class="result.className">{{ result.label }}</span>
                <small v-if="result.attempts">{{ result.attempts }}</small>
                <small class="num">最近测试 {{ time(status?.last_checked_ms) }}</small>
              </div>
              <div class="account-col">
                <span class="col-main">{{ availability?.status || '尚未执行' }}</span>
                <small class="num">下次可执行 {{ time(availability?.next_allowed_ms) }}</small>
              </div>
              <div class="account-col num">
                <template v-if="taskMode(task.state.settings) === 'question'">
                  <span class="col-main">问答巡检</span>
                  <small>思考强度：{{ effortLabel(task.state.settings.effort) }}</small>
                  <small>仅记录结果，不自动停用</small>
                </template>
                <template v-else>
                  <span class="col-main">降级命中 {{ status?.streak || 0 }} / {{ task.state.settings.degradation_policy === 'immediate' ? 1 : 2 }}</span>
                  <small>账号处置 {{ actionLabel(status?.action || '') }}</small>
                  <small v-if="status?.action_detail">{{ status.action_detail }}</small>
                </template>
              </div>
              <button class="account-control" :disabled="busy || !task.state.settings.scheduled"
                :aria-label="(status?.paused ? '继续监控 ' : '暂停监控 ') + task.name + ' / ' + (account?.name || id)"
                @click="control(!status?.paused, task, id)">{{ status?.paused ? '继续' : '暂停' }}</button>
            </li>
          </ul>
          <p v-else-if="!groupedView" class="muted">{{ task.state.settings.group_ids?.length ? '暂未同步到监控账号' : '尚未配置监控账号' }}</p>
        </details>
        </div>
      </article>
    </div>
    <details class="question-preview"><summary>执行说明</summary><div class="help">
      <p>关闭页面仍会执行，每轮维护处理一个到期账号，同账号串行，繁忙时顺延</p>
      <p>后台总预算180秒，每次最多60秒，含初次最多3次尝试并遵守Retry-After，整轮计1次，确认复测另计1次，仍受每日上限和禁测时段约束</p>
      <p>开启空闲延长后，无该账号请求时逐级翻倍（2/4/8倍，最多3次）且不计次，不影响确认复测</p>
      <p>空闲等待期间，原账号的新请求完成后触发探针并恢复原间隔，后台仍保留轮询</p>
      <p>额度不足后，收到同账号成功请求或检测到新可用额度时优先复测，仍遵守等待时间和任务限制</p>
      <p>按分组监控时，后台维护会同步成员变化，排除账号不参与检测，实际成员超过 50 个时停止该任务检测</p>
      <p>暂停或保存会清空确认链，不撤回已发请求，继续后按间隔执行，关闭任务同时关闭自动停用</p>
      <p>仅疑似降级按策略停用，超时或错误不触发停用，停用影响宿主账号且不会自动恢复，未确认动作需在账号管理核对</p>
      <p>内部通道由宿主指定账号，绑定 Key 时按 Key 限定范围。未配置代理时服务器直连，已配置则固定走账号代理，失败不回退，令牌需在宿主刷新</p>
      <p>问答巡检模式支持 OpenAI OAuth 与 SIWC 账号，通过宿主 Key 调用官方 Responses API 执行题目并记录答对/答错/失败历史，不触发自动停用，不响应 Codex turnStateCheck 唤醒</p>
    </div></details>
  </section>

  <dialog ref="deleteDialog" class="dialog monitor-delete" aria-labelledby="monitor-delete-title" aria-describedby="monitor-delete-description" @close="deleteClosed" @cancel="busy && $event.preventDefault()">
    <template v-if="deletingTask">
      <div class="section-head"><strong id="monitor-delete-title">删除监控任务</strong></div>
      <p id="monitor-delete-description">确认删除「{{ deletingTask.name }}」及其次数统计和处置明细？测试历史保留，不改变账号启用状态。此操作不可撤销。</p>
      <p class="muted">测试在途、隔离中或有待确认的停用动作时不可删除。若停用结果未确认，仅当宿主确认对应账号已删除时才能删除任务。</p>
      <div v-if="deleteError" role="alert" class="alert error">{{ deleteError }}</div>
      <div class="runbar"><span></span><div class="inline"><button :disabled="busy" @click="deleteDialog?.close()">取消</button><button class="danger" :disabled="busy" @click="deleteTask">{{ busy ? '删除中' : '确认删除' }}</button></div></div>
    </template>
  </dialog>
  <dialog ref="dialog" class="dialog monitor-editor" aria-labelledby="monitor-editor-title" @close="editorClosed" @cancel="busy && $event.preventDefault()">
    <form v-if="editorOpen && settings" @submit.prevent="save">
      <div class="section-head"><strong id="monitor-editor-title">{{ editingId === null ? '创建监控任务' : '编辑监控任务' }}</strong><button type="button" aria-label="关闭任务编辑" :disabled="busy" @click="dialog?.close()">关闭</button></div>
      <div v-if="staleEditor" role="alert" class="alert warning">任务设置已变化，未保存内容已保留，请重载任务后再保存</div>
      <div class="editor-body">
        <fieldset :disabled="busy" class="editor-sections">
          <section class="editor-section">
            <div class="mode-bar">
              <div class="segments monitor-mode" role="group" aria-label="监控模式">
                <button type="button" :class="{ active: settings.mode === 'probe' }" :aria-pressed="settings.mode === 'probe'" @click="selectMonitorMode('probe')">门票探针 (仅 OAuth)</button>
                <button type="button" :class="{ active: settings.mode === 'question' }" :aria-pressed="settings.mode === 'question'" @click="selectMonitorMode('question')">问答巡检 (支持 OAuth / SIWC)</button>
              </div>
            </div>
            <label>任务名称<input v-model="taskName" required autofocus aria-label="任务名称"></label>
            <div class="form-grid model-grid">
              <label>监控客户端Key<select v-model="settings.client_key_id" aria-label="监控客户端Key" @change="changeKey">
                <option v-if="settings.mode === 'probe'" :value="null">{{ internalChannel }}</option>
                <option v-else disabled :value="null">请选择 Key（问答巡检须绑定 Key）</option>
                <option v-if="activeKey === undefined" disabled :value="settings.client_key_id">{{ settings.client_key_id === '' ? (settings.mode === 'question' ? '请选择客户端 Key' : '请选择探针通道') : '原 Key 不可用，请重新选择' }}</option>
                <option v-for="key in props.keys.filter(k => k.enabled)" :key="key.id" :value="key.id">{{ key.name || key.id }}</option>
              </select></label>
              <label v-if="settings.mode === 'probe' && settings.client_key_id === null">监控模型<input v-model.trim="settings.model" aria-label="监控模型" placeholder="输入实际上游模型名"></label>
              <label v-else-if="activeKey === undefined || !activeKey">监控模型<input disabled :value="settings.model" aria-label="监控模型"></label>
              <label v-else>监控模型<select v-model="settings.model" aria-label="监控模型" :disabled="modelsLoading || !models.length"><option v-if="!models.length" :value="modelsError ? settings.model : ''">{{ modelsLoading ? '正在加载可见模型' : modelsError ? settings.model || '模型加载失败' : settings.client_key_id ? '暂无可见模型' : '请先选择Key' }}</option><option v-for="model in models" :key="model" :value="model">{{ model }}</option></select><small v-if="modelsError" role="alert">模型加载失败 {{ modelsError }} <button class="text-button" type="button" @click="loadModels(true)">重试</button></small><small v-else-if="settings.client_key_id && !modelsLoading && !models.length">所选Key暂无可见模型，请在宿主检查模型范围</small></label>
            </div>
            <div v-if="settings.mode === 'question'" class="form-grid question-grid">
              <label>巡检题目<select v-model="settings.question_id" aria-label="巡检题目">
                <option v-if="!props.questions.length" :value="null" disabled>暂无可用题目</option>
                <option v-if="settings.question_id && props.questions.length && !props.questions.some(q => q.id === settings!.question_id)" :value="settings.question_id" disabled>原题目已移除（{{ settings.question_id }}）</option>
                <option v-for="q in props.questions" :key="q.id" :value="q.id">{{ q.title }}（{{ q.category }}）</option>
              </select></label>
              <label>思考强度<select v-model="settings.effort" aria-label="巡检思考强度">
                <option value="default">默认</option>
                <option value="low">低</option>
                <option value="medium">中</option>
                <option value="high">高</option>
                <option value="xhigh">极高</option>
                <option value="max">最高</option>
              </select></label>
            </div>
          </section>

          <section class="editor-section scope-section">
            <div class="scope-bar">
              <div class="segments scope-mode" role="group" aria-label="监控范围">
                <button type="button" aria-label="固定账号" :class="{ active: !byGroup }" :aria-pressed="!byGroup" @click="byGroup && selectMode(false)">
                  <svg class="inline-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M20 21v-2a4 4 0 0 0-4-4H8a4 4 0 0 0-4 4v2 M12 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8z" /></svg>固定账号
                </button>
                <button ref="groupModeButton" type="button" aria-label="按分组" :class="{ active: byGroup }" :aria-pressed="byGroup" @click="!byGroup && selectMode(true)">
                  <svg class="inline-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2 M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8z M22 21v-2a4 4 0 0 0-3-3.87 M16 3.13a4 4 0 0 1 0 7.75" /></svg>按分组
                </button>
              </div>
            </div>
            <AccountPicker v-if="!byGroup" v-model="settings.account_ids" :accounts="props.accounts" :mode="settings.mode === 'question' ? 'monitor_question' : 'monitor'" />
            <section v-else class="group-picker" aria-label="按分组监控">
              <p class="muted group-desc">{{ settings.mode === 'question' ? '自动同步已启用的 OpenAI OAuth / SIWC 账号，跨组去重，空组也可保存' : '自动同步已启用的 OpenAI OAuth 账号（不含 SIWC），跨组去重，空组也可保存' }}<br>超过 {{ limit }} 个账号会暂停该任务的检测</p>
              <p v-if="settings.auto_disable" class="alert warning">新加入分组的账号也会应用自动停用策略</p>
              <div v-if="groupLoadError" role="alert" class="alert error">
                分组加载失败：{{ groupLoadError }}
                <button type="button" class="text-button" @click="retryGroups">重试</button>
              </div>
              <p v-else-if="!groups" role="status" class="muted">正在加载分组</p>
              <template v-else>
                <div class="selection-header group-header">
                  <div class="inline">
                    <strong>监控分组</strong><span class="muted num">已选 {{ selectedGroups.size }} / {{ limit }}</span>
                    <span class="badge" :class="previewCount > limit ? 'failed' : 'healthy'" role="status">预计监控 {{ previewCount }} 个账号</span>
                  </div>
                  <input v-model="groupSearch" type="search" aria-label="搜索分组" placeholder="搜索分组名称或 ID" @keydown.enter.prevent>
                </div>
                <div class="question-list group-options">
                  <label v-for="group in groupOptions" :key="group.id" class="choice">
                    <input v-model="settings.group_ids" type="checkbox" :value="group.id"
                      :disabled="!selectedGroups.has(group.id) && (!group.enabled || selectedGroups.size >= limit)">
                    <span>{{ group.name }}<small v-if="!group.enabled">{{ groupsById.has(group.id) ? '已停用' : '已移除' }}</small></span>
                  </label>
                  <span v-if="!groupOptions.length" class="muted empty-inline">暂无匹配分组</span>
                </div>
                <p v-if="groupIssue" class="alert warning" role="alert">{{ groupIssue }}</p>
                <details v-if="members.size || excluded.size" class="question-preview exclusion-panel">
                  <summary>排除账号（可选，已排除 {{ excluded.size }} / {{ limit }}）</summary>
                  <div class="exclusion-body">
                    <input v-model="memberSearch" type="search" aria-label="搜索排除账号" placeholder="搜索别称、邮箱、分组或 ID" @keydown.enter.prevent>
                    <GroupTags v-if="memberGroups.length" v-model="memberGroup" :groups="memberGroups" :ungrouped="false" />
                    <div class="question-list group-options">
                      <label v-for="id in exclusionOptions" :key="id" class="choice">
                        <input v-model="settings.excluded_account_ids" type="checkbox" :value="id" :disabled="!excluded.has(id) && excluded.size >= limit">
                        <span>
                          <AccountIdentity :account="accountsById.get(id)" :fallback="id" />
                          <small v-if="!members.has(id)">不在当前分组监控范围内</small>
                        </span>
                      </label>
                      <span v-if="!exclusionOptions.length" class="muted empty-inline">暂无匹配账号</span>
                    </div>
                  </div>
                </details>
              </template>
            </section>
          </section>

          <section class="editor-section" :class="{ 'full-span': settings.mode === 'question' }">
            <div class="inline monitor-toggles">
              <label class="choice toggle-pill"><input v-model="settings.scheduled" type="checkbox" @change="!settings.scheduled && (settings.auto_disable = false)">{{ settings.mode === 'question' ? '启用定时巡检' : '启用定时探针' }}</label>
              <label class="choice toggle-pill"><input v-model="settings.idle_backoff" type="checkbox">空闲时逐级翻倍（最多3次）</label>
            </div>
            <div class="form-grid">
              <label>测试间隔（分钟）<input v-model.number="settings.interval_minutes" type="number" min="5" max="1440" step="1"></label>
              <label>每日每账号最大测试次数<input v-model.number="settings.daily_max" type="number" aria-label="每日每账号最大测试次数" min="1" max="1440" step="1"><small>{{ settings.mode === 'question' ? '每次问答巡检计1次，消耗所选 Key 额度' : '一次探针任务计1次，确认复测另计1次' }}</small></label>
            </div>
            <div class="quiet-row">
              <label class="choice toggle-pill"><input v-model="quietEnabled" type="checkbox">启用不测试时段</label>
              <div v-if="settings.quiet_hours" class="inline quiet-times">
                <label>不测试开始<input v-model="settings.quiet_hours.start" type="time" aria-label="不测试开始" required></label>
                <label>不测试结束<input v-model="settings.quiet_hours.end" type="time" aria-label="不测试结束" required></label>
              </div>
            </div>
            <p v-if="settings.mode === 'question'" class="muted field-hint">北京时间每日零点重置，时段可跨午夜；问答巡检记录答对/答错/失败历史，不触发自动停用，不响应 Codex turnStateCheck 唤醒</p>
            <p v-else class="muted field-hint">北京时间每日零点重置，时段可跨午夜，限制优先于复测，手动探针不计数、不触发自动停用</p>
          </section>

          <section v-if="settings.mode === 'probe'" class="editor-section risk-section" :class="{ active: settings.auto_disable }">
            <label class="choice toggle-pill risk-toggle"><input v-model="settings.auto_disable" type="checkbox" :disabled="!settings.scheduled">启用自动停用账号</label>
            <div v-if="settings.auto_disable" class="alert warning">仅明确疑似降级时触发停用，{{ settings.degradation_policy === 'immediate' ? '立即停用不复测，误停风险较高' : '等待后复测仍疑似降级才停用' }}，账号不会自动恢复</div>
            <div class="form-grid">
              <label>降级处理策略<select v-model="settings.degradation_policy" aria-label="降级处理策略"><option value="confirm">延迟复测，仍疑似降级时停用</option><option value="immediate">首次疑似降级立即停用，不复测</option></select></label>
              <label v-if="settings.degradation_policy === 'confirm'">复测等待（秒）<input v-model.number="settings.confirmation_delay_seconds" aria-label="复测等待（秒）" type="number" min="1" max="86400" step="1"><small>到期后由宿主维护回调执行，实际等待可能更长</small></label>
            </div>
          </section>
        </fieldset>
      </div>
      <div class="runbar editor-footer">
        <div v-if="editorError" role="alert" class="alert error">{{ editorError }}</div>
        <button type="button" class="reload-btn" :disabled="busy" @click="reloadTask">{{ editingId === null ? '重载默认设置' : '重载任务' }}</button>
        <div class="inline footer-primary">
          <button type="button" :disabled="busy" @click="dialog?.close()">取消</button>
          <button class="primary" type="submit" :disabled="busy || modelsLoading || staleEditor || groupBlocked">{{ busy ? '处理中' : '保存任务' }}</button>
        </div>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.monitor, .dialog { min-width: 0; overflow-wrap: anywhere; border: 0; }
.section-head, .runbar, .status-segments { flex-wrap: wrap; }
.inline, .inline > *, .monitor-accounts li > * { min-width: 0; }
.inline-icon { flex: none; width: 15px; height: 15px; fill: none; stroke: currentColor; stroke-width: 1.75; stroke-linecap: round; stroke-linejoin: round; }
.monitor-toolbar { gap: 6px; }
.batch-controls { gap: 4px; padding-inline: 2px; }
.monitor-summary { display: flex; flex-wrap: wrap; gap: 6px 14px; margin-bottom: 12px; }
.monitor-summary [role=status] { color: var(--primary); font-weight: 550; }
.filters { gap: 8px; padding: 10px 12px; border-radius: 10px; background: var(--surface-sunken); }
.filters input { flex: 1 1 220px; max-width: 360px; margin-left: auto; background: var(--surface); }
.status-segments { background: var(--surface); }
.status-segments button { font-variant-numeric: tabular-nums; }
.status-segments .is-alert { color: var(--danger); }
.status-segments .is-alert.active { background: var(--danger-bg); color: var(--danger); }
.monitor-task {
  margin-top: 12px;
  background: var(--surface-subtle);
  border-radius: 12px;
  padding: 14px;
  box-shadow: inset 3px 0 0 var(--border);
}
.monitor-task:has(.task-title-group .badge.healthy) { box-shadow: inset 3px 0 0 var(--primary); }
.monitor-task:has(.task-title-group .badge.failed) { box-shadow: inset 3px 0 0 var(--danger); }
.task-head { margin-bottom: 8px; align-items: flex-start; }
.task-title-group { gap: 6px 8px; }
.task-title-group > strong { font-size: 14.5px; font-weight: 650; }
.task-actions { gap: 8px; align-items: center; }
.task-ops { gap: 5px; }
.task-delete {
  margin-left: 4px;
  padding-left: 10px;
  background: transparent;
  color: var(--danger);
  position: relative;
}
.task-delete::before {
  content: "";
  position: absolute;
  left: -4px;
  top: 7px;
  bottom: 7px;
  width: 1px;
  background: var(--border);
}
.task-delete:hover:not(:disabled) { background: var(--danger-bg); color: var(--danger); }
.monitor-task button:not(.text-button), .status-segments button, .scope-mode button { padding: 5px 10px; font-size: 12.5px; min-height: 31px; }
.task-info { gap: 4px 14px; margin-bottom: 10px; }
.task-model { color: var(--text); font-weight: 600; }
.filters + .group-tags { margin-top: 8px; }
.monitor-accounts { list-style: none; padding: 0; margin: 5px 0 0; font-size: 13px; line-height: 1.4; }
.monitor-accounts li {
  display: grid; align-items: center; gap: 8px 14px; padding: 10px 12px;
  grid-template-columns: minmax(0, 1.25fr) repeat(2, minmax(0, 1fr)) minmax(0, 0.78fr) auto;
  background: var(--surface); border-radius: 9px;
}
.monitor-accounts li + li { margin-top: 4px; }
.monitor-accounts.grouped :deep(.identity-groups) { display: none; }
.monitor-accounts li:has(.badge.degraded) { box-shadow: inset 3px 0 0 var(--warning); }
.monitor-accounts li:has(.badge.failed) { box-shadow: inset 3px 0 0 var(--danger); }
.monitor-accounts li:has(.badge.healthy) { box-shadow: inset 3px 0 0 color-mix(in srgb, var(--primary) 50%, transparent); }
.account-col { display: grid; gap: 1px; }
.col-main { color: var(--text); font-weight: 500; }
.monitor-accounts .badge { max-width: 100%; white-space: normal; }
.result-link { display: inline-flex; max-width: 100%; flex-wrap: wrap; align-items: center; gap: 6px; padding: 2px 4px; margin: -2px -4px; text-align: left; }
.result-link:hover { text-decoration: underline; }
.dialog { color: var(--text); width: calc(100% - 24px); }
.monitor-delete { max-width: 460px; }
.monitor-delete p { margin: 0 0 10px; line-height: 1.6; }
.monitor-editor { max-width: 1080px; max-height: min(calc(var(--visible-height) - 24px), 840px); padding: 0; overflow: hidden; }
.monitor-editor form { display: flex; flex-direction: column; max-height: inherit; }
.monitor-editor form > .section-head {
  position: static;
  margin: 0;
  padding: 14px 20px 12px;
  border-bottom: 1px solid var(--border);
  flex: none;
}
.monitor-editor form > .alert { flex: none; max-height: 84px; overflow: auto; margin: 10px 20px 0; }
.editor-body { flex: 1 1 auto; min-height: 0; overflow: auto; overscroll-behavior: contain; padding: 14px 20px 18px; }
.editor-sections { display: grid; gap: 14px; }
.editor-section {
  padding: 14px;
  border-radius: 11px;
  background: var(--surface-subtle);
}
.editor-section .form-grid {
  grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
  gap: 12px;
  margin: 12px 0 0;
}
.model-grid { margin-top: 12px; }
.mode-bar { margin-bottom: 12px; }
.monitor-mode {
  display: inline-grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  width: min(100%, 460px);
  background: var(--surface);
  padding: 4px;
  gap: 4px;
}
.monitor-mode button { min-height: 36px; font-weight: 550; }
.monitor-mode button.active { background: var(--tint); color: var(--primary); box-shadow: none; }
.question-grid { margin-top: 12px; }
.scope-section { background: var(--surface-sunken); }
.scope-bar { margin-bottom: 12px; }
.scope-mode {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  width: min(100%, 340px);
  background: var(--surface);
  padding: 4px;
  gap: 4px;
}
.scope-mode button { min-height: 36px; font-weight: 550; }
.scope-mode button.active { background: var(--tint); color: var(--primary); box-shadow: none; }
.group-picker { display: grid; gap: 10px; }
.group-desc { margin: 0; }
.group-header { margin: 2px 0 0; gap: 8px; }
.group-header input { flex: 1 1 200px; max-width: 300px; background: var(--surface); }
.group-options { margin: 0; }
.group-options .choice { padding: 8px 10px; background: var(--surface); overflow-wrap: anywhere; }
.group-options .choice:has(:disabled) { color: var(--muted); cursor: not-allowed; opacity: 0.72; }
.group-options small { color: var(--warning); }
.empty-inline { grid-column: 1 / -1; padding: 12px 6px; }
.exclusion-panel { margin-top: 4px; padding-top: 10px; }
.exclusion-body { display: grid; gap: 8px; margin-top: 8px; }
.exclusion-body > input { background: var(--surface); }
.scope-section :deep(.picker) { margin-top: 0; padding: 0; background: transparent; border-radius: 0; }
.monitor-editor :deep(.account-list) { max-height: none; }
.monitor-toggles { margin: 0; gap: 8px 10px; }
.toggle-pill {
  background: var(--surface);
  padding: 7px 11px;
  border-radius: 8px;
}
.toggle-pill:hover { background: var(--surface-alt); }
.toggle-pill:has(:checked) { background: var(--tint); color: var(--primary); }
.quiet-row { display: flex; flex-wrap: wrap; align-items: flex-end; gap: 10px 14px; margin-top: 12px; }
.quiet-times { gap: 10px; }
.quiet-times label { min-width: 112px; }
.risk-section {
  background: color-mix(in srgb, var(--warning) 4%, var(--surface-subtle));
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--warning) 16%, transparent);
}
.risk-section.active {
  background: color-mix(in srgb, var(--warning) 8%, var(--surface-subtle));
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--warning) 35%, transparent);
}
.risk-toggle { width: fit-content; max-width: 100%; }
.risk-toggle:has(:checked) { background: var(--warning-bg); color: var(--warning); }
.risk-section .alert { margin: 10px 0 0; }
.monitor-editor label, .monitor-editor select, .monitor-editor input { min-width: 0; max-width: 100%; }
.editor-footer {
  flex: none;
  margin: 0;
  padding: 12px 20px;
  border-top: 1px solid var(--border);
  background: var(--surface);
  gap: 8px 12px;
}
.editor-footer .error { flex-basis: 100%; max-height: calc(var(--visible-height) * 0.16); overflow-y: auto; margin: 0; }
.reload-btn { background: transparent; color: var(--muted); padding-inline: 8px; }
.reload-btn:hover:not(:disabled) { background: var(--surface-alt); color: var(--text); }
.footer-primary { margin-left: auto; gap: 8px; }
.help p { margin: 0 0 8px; }
.help p:last-child { margin-bottom: 0; }
@media (min-width: 1024px) {
  .editor-sections { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .editor-section:first-child, .scope-section, .editor-section.full-span { grid-column: 1 / -1; }
  .editor-section:first-child { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 2fr); gap: 12px; }
  .editor-section:first-child > .mode-bar, .editor-section:first-child > .question-grid { grid-column: 1 / -1; margin: 0; }
  .editor-section .model-grid { margin-top: 0; }
  .monitor-accounts li { padding-block: 8px; }
}
@media (max-width: 960px) {
  .monitor-accounts li { grid-template-columns: repeat(2, minmax(0, 1fr)) auto; }
  .account-control { grid-column: 3; grid-row: 1; }
}
@media (max-width: 600px) {
  .monitor-task { padding: 11px; }
  .monitor-accounts li { padding: 10px; grid-template-columns: minmax(0, 1fr) auto; }
  .monitor-accounts li > div:not(.identity) { grid-column: 1 / -1; }
  .account-control { grid-column: 2; grid-row: 1; align-self: start; }
  .task-actions { width: 100%; justify-content: space-between; }
  .task-delete { margin-left: 0; padding-left: 8px; }
  .task-delete::before { display: none; }
  .filters { padding: 8px; }
  .status-segments { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); width: 100%; }
  .filters input, .group-header input { max-width: 100%; width: 100%; }
  .scope-mode { width: 100%; }
  .monitor-editor { width: calc(100% - 16px); max-width: calc(100% - 16px); max-height: calc(var(--visible-height) - 16px); }
  .monitor-editor form > .section-head { padding: 11px 14px 10px; }
  .monitor-editor form > .alert { margin: 8px 14px 0; }
  .editor-body { padding: 10px 14px 14px; }
  .editor-section { padding: 11px; }
  .editor-footer { padding: 10px 14px; gap: 6px 8px; }
  .editor-footer button { padding-inline: 10px; font-size: 13px; }
  .footer-primary { flex: 1 1 auto; justify-content: flex-end; }
  .footer-primary .primary { min-width: 92px; }
}
@media (max-width: 380px) {
  .reload-btn { order: 2; width: 100%; justify-content: center; min-height: 30px; font-size: 12px; }
  .footer-primary { order: 1; width: 100%; display: grid; grid-template-columns: 1fr 1.4fr; }
}
</style>
