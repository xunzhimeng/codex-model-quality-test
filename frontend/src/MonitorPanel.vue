<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import { request, type Account, type Key, type TestRecord } from './api'
import { resultView } from './result'
import { useModels } from './models'
import { matchesAccount } from './directory'
import AccountIdentity from './AccountIdentity.vue'
import AccountPicker from './AccountPicker.vue'
interface Settings { scheduled: boolean; auto_disable: boolean; interval_minutes: number; model: string; client_key_id: string | null; account_ids: string[]; daily_max: number; quiet_hours: { start: string; end: string } | null; degradation_policy: 'confirm' | 'immediate'; confirmation_delay_seconds: number; idle_backoff: boolean }
interface Status { next_due_ms: number; streak: number; last_status: string; last_checked_ms: number | null; action: string; action_detail: string; paused: boolean; total_runs: number; daily_runs: number; confirm_due_ms: number | null; idle_deferred_since_ms?: number | null; idle_backoff_level?: number; last_result?: TestRecord | null }
interface State { generation: string; settings: Settings; accounts: Record<string, Status>; last_tick_ms: number | null; last_error: string | null; paused: boolean; control_revision: number }
interface Task { id: string; name: string; state: State; availability: Record<string, { status: string; next_allowed_ms: number | null }>; total_runs: number; daily_runs: number }
interface Snapshot { tasks: Task[]; defaults: Settings; total_runs: number; daily_runs: number; timezone: string; now_ms: number; control_revision: number }
const props = defineProps<{ accounts: Account[]; keys: Key[] }>()
const snapshot = ref<Snapshot | null>(null), busy = ref(false), error = ref(''), notice = ref('')
const dialog = ref<HTMLDialogElement | null>(null), refreshButton = ref<HTMLButtonElement | null>(null), editorOpen = ref(false), editingId = ref<string | null>(null), editGeneration = ref<string | null>(null)
const deleteDialog = ref<HTMLDialogElement | null>(null), deleteOpen = ref(false), deletingTask = ref<Task | null>(null), deleteError = ref('')
const emit = defineEmits<{ detail: [record: TestRecord]; refresh: [] }>()
const settings = ref<Settings | null>(null), taskName = ref(''), editorError = ref('')
const search = ref('')
const statuses = ['全部', '运行中', '已暂停', '未启用'] as const
const selectedStatus = ref<typeof statuses[number]>('全部')
let previousFocus: HTMLElement | null = null
const quietEnabled = computed({ get: () => !!settings.value?.quiet_hours, set: enabled => { if (settings.value) settings.value.quiet_hours = enabled ? { start: '23:00', end: '07:00' } : null } })
const { models, modelsLoading, modelsError, loadModels } = useModels(() => settings.value?.client_key_id || null, computed({ get: () => settings.value?.model || '', set: value => { if (settings.value) settings.value.model = value } }))
const accountsById = computed(() => new Map(props.accounts.map(account => [account.id, account])))
const statusCounts = computed(() => {
  const tasks = snapshot.value?.tasks || []
  const counts = { 全部: tasks.length, 运行中: 0, 已暂停: 0, 未启用: 0 }
  for (const task of tasks) counts[taskStatus(task)]++
  return counts
})
const visibleTasks = computed(() => {
  const query = search.value.trim().toLowerCase()
  return (snapshot.value?.tasks || []).filter(task => {
    if (selectedStatus.value !== '全部' && selectedStatus.value !== taskStatus(task)) return false
    const { model, account_ids } = task.state.settings
    if (!query || `${task.name} ${model}`.toLowerCase().includes(query)) return true
    return account_ids.some(id => {
      const account = accountsById.value.get(id)
      return account ? matchesAccount(account, query) : id.toLowerCase().includes(query)
    })
  })
})
const editedTask = computed(() => snapshot.value?.tasks.find(task => task.id === editingId.value))
const staleEditor = computed(() => editingId.value !== null && (!editedTask.value || editedTask.value.state.generation !== editGeneration.value))
function copySettings(value: Settings): Settings { return { ...value, idle_backoff: Boolean(value.idle_backoff), account_ids: [...value.account_ids], quiet_hours: value.quiet_hours ? { ...value.quiet_hours } : null } }
function time(value: number | null | undefined) { return value ? new Date(value).toLocaleString('zh-CN', { hour12: false, timeZone: snapshot.value?.timezone || 'Asia/Shanghai' }) : '—' }
function accountRows(task: Task) {
  return task.state.settings.account_ids.map(id => {
    const status = task.state.accounts[id]
    return { id, account: accountsById.value.get(id), status, record: status?.last_result, result: accountResult(status), availability: task.availability[id] }
  })
}
function accountResult(status?: Status) { return resultView(status?.last_result || { status: status?.last_status || '' }) }
function actionLabel(action: string) { return ({ pending: '停用待确认', disabled: '已自动停用', unconfirmed: '停用未确认' } as Record<string, string>)[action] || '—' }
function taskStatus(task: Task) { return !task.state.settings.scheduled ? '未启用' : task.state.paused ? '已暂停' : '运行中' }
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
  try { snapshot.value = await request<Snapshot>('monitor') }
  catch (e) { error.value = failure(e) } finally { busy.value = false }
}
function adopt(task: Task | null) {
  if (!snapshot.value) return
  editingId.value = task?.id || null; editGeneration.value = task?.state.generation || null
  taskName.value = task?.name || ''; settings.value = copySettings(task?.state.settings || snapshot.value.defaults)
  editorError.value = ''
}
async function openEditor(task: Task | null, event: Event) {
  if (busy.value || !snapshot.value) return
  previousFocus = event.currentTarget as HTMLElement
  adopt(task); editorOpen.value = true
  await nextTick()
  dialog.value?.showModal()
  dialog.value?.querySelector<HTMLInputElement>('input[aria-label="任务名称"]')?.focus()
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
    await loadModels()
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
  if (value.account_ids.length > 50) { editorError.value = '每个任务最多选择50个账号'; return }
  if (modelsLoading.value) { editorError.value = '模型目录正在加载，请稍后保存'; return }
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor', { task_id: editingId.value, name: taskName.value.trim(), settings: copySettings(value), expected_generation: editGeneration.value })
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
  deleteDialog.value?.showModal()
  deleteDialog.value?.querySelector<HTMLButtonElement>('button')?.focus()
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
  const value = copySettings(task.state.settings)
  value.scheduled = !value.scheduled
  if (!value.scheduled) value.auto_disable = false
  busy.value = true; error.value = ''; notice.value = ''
  try {
    snapshot.value = await request<Snapshot>('monitor', { task_id: task.id, name: task.name, settings: value, expected_generation: task.state.generation })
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
    <div class="section-head">
      <strong>定时探针与自动停用 <span v-if="snapshot" class="muted">{{ snapshot.tasks.length }} / 10 个任务</span></strong>
      <div class="inline">
        <button ref="refreshButton" :disabled="busy" @click="refreshAll">刷新状态</button>
        <button :disabled="busy || !snapshot?.tasks.length" @click="control(true)">暂停全部</button>
        <button :disabled="busy || !snapshot?.tasks.length" @click="control(false)">继续全部</button>
        <button class="primary" :disabled="busy || !snapshot || snapshot.tasks.length >= 10" @click="openEditor(null, $event)">创建任务</button>
      </div>
    </div>
    <div v-if="error" role="alert" class="alert error">{{ error }}</div>
    <div class="monitor-summary muted"><span v-if="snapshot">累计 {{ snapshot.total_runs }} · 今日 {{ snapshot.daily_runs }} · 北京时间</span><span v-if="notice" role="status">{{ notice }}</span></div>
    <p v-if="!snapshot" class="empty">{{ busy ? '正在加载任务' : '未加载监控状态，请刷新重试' }}</p>
    <p v-else-if="!snapshot.tasks.length" class="empty">暂无监控任务</p>
    <div v-else class="monitor-task-list">
      <div class="inline filters">
        <div class="segments" role="group" aria-label="按任务状态筛选">
          <button v-for="status in statuses" :key="status" :class="{ active: selectedStatus === status }"
            :aria-pressed="selectedStatus === status" @click="selectedStatus = status">{{ status }} {{ statusCounts[status] }}</button>
        </div>
        <input v-model="search" type="search" aria-label="搜索任务、模型、账号或分组" placeholder="搜索任务、模型、账号或分组">
      </div>
      <p v-if="!visibleTasks.length" class="empty">暂无匹配的任务 <button class="text-button" @click="search = ''; selectedStatus = '全部'">清除筛选</button></p>
      <article v-for="task in visibleTasks" :key="task.id" class="monitor-task">
        <div class="section-head">
          <div class="inline">
            <strong>{{ task.name }}</strong>
            <span class="badge" :class="{ healthy: task.state.settings.scheduled && !task.state.paused }">{{ taskStatus(task) }}</span>
            <span class="badge" :class="{ degraded: task.state.settings.auto_disable }">{{ task.state.settings.auto_disable ? '自动停用' : '仅监测' }}</span>
          </div>
          <div class="inline">
            <button :disabled="busy" :aria-label="'编辑任务 ' + task.name" @click="openEditor(task, $event)">编辑</button>
            <button class="danger" :disabled="busy" :aria-label="'删除任务 ' + task.name" @click="openDelete(task, $event)">删除</button>
            <button :disabled="busy" :aria-label="(task.state.settings.scheduled ? '关闭任务 ' : '启用任务 ') + task.name" @click="toggleScheduled(task)">{{ task.state.settings.scheduled ? '关闭任务' : '启用任务' }}</button>
            <button :disabled="busy || !task.state.settings.scheduled" :aria-label="(task.state.paused ? '继续任务 ' : '暂停任务 ') + task.name" @click="control(!task.state.paused, task)">{{ task.state.paused ? '继续' : '暂停' }}</button>
          </div>
        </div>
        <div class="inline muted task-info">
          <span>{{ task.state.settings.model || '未选模型' }}</span>
          <span>每 {{ task.state.settings.interval_minutes }} 分钟{{ task.state.settings.idle_backoff ? `（空闲最高 ${task.state.settings.interval_minutes * 8} 分钟）` : '' }}</span>
          <span>日限 {{ task.state.settings.daily_max }} 次/账号</span>
          <span>累计 {{ task.total_runs }} / 今日 {{ task.daily_runs }}</span>
          <span>检查 {{ time(task.state.last_tick_ms) }}</span>
        </div>
        <div v-if="task.state.last_error" role="alert" class="alert warning">{{ task.state.last_error }}</div>
        <details open>
          <summary>账号详情（{{ task.state.settings.account_ids.length }}）</summary>
          <ul v-if="task.state.settings.account_ids.length" class="monitor-accounts">
            <li v-for="{ id, account, status, availability, record, result } in accountRows(task)" :key="id">
              <div class="identity">
                <AccountIdentity :account="account" :fallback="id" />
                <small>累计 {{ status?.total_runs || 0 }} / 今日 {{ status?.daily_runs || 0 }}</small>
              </div>
              <div>
                <button v-if="record" class="text-button result-link"
                  :aria-label="`${account?.name || id} 的测试详情：${result.label}`" @click="emit('detail', record)">
                  <span class="badge" :class="result.className">{{ result.label }}</span>详情
                </button>
                <span v-else class="badge" :class="result.className">{{ result.label }}</span>
                <small v-if="result.attempts">{{ result.attempts }}</small>
                <small>最近测试 {{ time(status?.last_checked_ms) }}</small>
              </div>
              <div>
                {{ availability?.status || '尚未执行' }}
                <small>下次可执行 {{ time(availability?.next_allowed_ms) }}</small>
              </div>
              <div>
                降级命中 {{ status?.streak || 0 }} / {{ task.state.settings.degradation_policy === 'immediate' ? 1 : 2 }}
                <small>账号处置 {{ actionLabel(status?.action || '') }}</small>
                <small v-if="status?.action_detail">{{ status.action_detail }}</small>
              </div>
              <button class="account-control" :disabled="busy || !task.state.settings.scheduled"
                :aria-label="(status?.paused ? '继续监控 ' : '暂停监控 ') + task.name + ' / ' + (account?.name || id)"
                @click="control(!status?.paused, task, id)">{{ status?.paused ? '继续' : '暂停' }}</button>
            </li>
          </ul>
          <p v-else class="empty">尚未配置监控账号</p>
        </details>
      </article>
    </div>
    <details class="question-preview"><summary>执行说明</summary><div class="help">
      <p>关闭页面仍会执行，每轮维护处理一个到期账号，同账号串行，繁忙时顺延</p>
      <p>后台总预算180秒，每次最多60秒，含初次最多3次尝试并遵守Retry-After，整轮计1次，确认复测另计1次，仍受每日上限和禁测时段约束</p>
      <p>开启空闲延长后，无该账号请求时逐级翻倍（2/4/8倍，最多3次）且不计次，有新请求恢复原间隔，不影响确认复测</p>
      <p>暂停或保存会清空确认链，不撤回已发请求，继续后按间隔执行，关闭任务同时关闭自动停用</p>
      <p>仅疑似降级按策略停用，超时或错误不触发停用，停用影响宿主账号且不会自动恢复，未确认动作需在账号管理核对</p>
      <p>未配置代理时服务器直连，已配置则固定走账号代理，失败不回退，Key仅限定范围不计账单，令牌需在宿主刷新</p>
    </div></details>
  </section>

  <dialog ref="deleteDialog" class="dialog monitor-delete" aria-labelledby="monitor-delete-title" aria-describedby="monitor-delete-description" @close="deleteClosed" @cancel="busy && $event.preventDefault()">
    <template v-if="deletingTask">
      <strong id="monitor-delete-title">删除监控任务</strong>
      <p id="monitor-delete-description">确认删除「{{ deletingTask.name }}」及其次数统计和处置明细？测试历史保留，不改变账号启用状态。此操作不可撤销。</p>
      <p class="muted">执行中或隔离中的测试、未确认停用动作会阻止删除，请先暂停并核对状态。</p>
      <div v-if="deleteError" role="alert" class="alert error">{{ deleteError }}</div>
      <div class="runbar"><span></span><div class="inline"><button :disabled="busy" @click="deleteDialog?.close()">取消</button><button class="danger" :disabled="busy" @click="deleteTask">{{ busy ? '删除中' : '确认删除' }}</button></div></div>
    </template>
  </dialog>
  <dialog ref="dialog" class="dialog monitor-editor" aria-labelledby="monitor-editor-title" @close="editorClosed" @cancel="busy && $event.preventDefault()">
    <form v-if="editorOpen && settings" @submit.prevent="save">
      <div class="section-head"><strong id="monitor-editor-title">{{ editingId === null ? '创建监控任务' : '编辑监控任务' }}</strong><button type="button" aria-label="关闭任务编辑" :disabled="busy" @click="dialog?.close()">关闭</button></div>
      <div v-if="staleEditor" role="alert" class="alert warning">任务设置已变化，未保存内容已保留，请重载任务后再保存</div>
      <div class="editor-body">
      <fieldset :disabled="busy">
        <label>任务名称<input v-model="taskName" required aria-label="任务名称"></label>
        <div class="inline monitor-toggles"><label class="choice"><input v-model="settings.scheduled" type="checkbox" @change="!settings.scheduled && (settings.auto_disable = false)">启用定时探针</label><label class="choice"><input v-model="settings.auto_disable" type="checkbox" :disabled="!settings.scheduled">启用自动停用账号</label><label class="choice"><input v-model="settings.idle_backoff" type="checkbox">空闲时逐级翻倍（最多3次）</label></div>
        <div v-if="settings.auto_disable" class="alert warning">仅明确疑似降级时触发停用，{{ settings.degradation_policy === 'immediate' ? '立即停用不复测，误停风险较高' : '等待后复测仍疑似降级才停用' }}，账号不会自动恢复</div>
        <div class="form-grid">
          <label>监控客户端Key<select v-model="settings.client_key_id" aria-label="监控客户端Key" @change="loadModels"><option :value="null">请选择</option><option v-for="key in props.keys.filter(k => k.enabled || k.id === settings?.client_key_id)" :key="key.id" :value="key.id">{{ key.name || key.id }}{{ key.enabled ? '' : '（已停用）' }}</option></select></label>
          <label>测试间隔（分钟）<input v-model.number="settings.interval_minutes" type="number" min="5" max="1440" step="1"></label>
          <label>监控模型<select v-model="settings.model" aria-label="监控模型" :disabled="modelsLoading || !models.length"><option v-if="!models.length" :value="modelsError ? settings.model : ''">{{ modelsLoading ? '正在加载可见模型' : modelsError ? settings.model || '模型加载失败' : settings.client_key_id ? '暂无可见模型' : '请先选择Key' }}</option><option v-for="model in models" :key="model" :value="model">{{ model }}</option></select><small v-if="modelsError" role="alert">模型加载失败 {{ modelsError }} <button class="text-button" type="button" @click="loadModels">重试</button></small><small v-else-if="settings.client_key_id && !modelsLoading && !models.length">所选Key暂无可见模型，请在宿主检查模型范围</small></label>
        </div>
        <div class="form-grid"><label>降级处理策略<select v-model="settings.degradation_policy" aria-label="降级处理策略"><option value="confirm">延迟复测，仍疑似降级时停用</option><option value="immediate">首次疑似降级立即停用，不复测</option></select></label><label v-if="settings.degradation_policy === 'confirm'">复测等待（秒）<input v-model.number="settings.confirmation_delay_seconds" aria-label="复测等待（秒）" type="number" min="1" max="86400" step="1"><small>到期后由宿主维护回调执行，实际等待可能更长</small></label></div>
        <div class="form-grid"><label>每日每账号最大测试次数<input v-model.number="settings.daily_max" type="number" aria-label="每日每账号最大测试次数" min="1" max="1440" step="1"><small>一次探针任务计1次，确认复测另计1次</small></label><label class="choice"><input v-model="quietEnabled" type="checkbox">启用不测试时段</label><div v-if="settings.quiet_hours" class="inline"><label>不测试开始<input v-model="settings.quiet_hours.start" type="time" aria-label="不测试开始" required></label><label>不测试结束<input v-model="settings.quiet_hours.end" type="time" aria-label="不测试结束" required></label></div></div>
        <p class="muted">北京时间每日零点重置，时段可跨午夜，限制优先于复测，手动探针不计数、不触发自动停用</p>
        <AccountPicker v-model="settings.account_ids" :accounts="props.accounts" mode="monitor" />
      </fieldset>
      </div>
      <div class="runbar">
        <div v-if="editorError" role="alert" class="alert error">{{ editorError }}</div>
        <button type="button" :disabled="busy" @click="reloadTask">{{ editingId === null ? '重载默认设置' : '重载任务' }}</button>
        <div class="inline">
          <button type="button" :disabled="busy" @click="dialog?.close()">取消</button>
          <button class="primary" type="submit" :disabled="busy || modelsLoading || staleEditor">{{ busy ? '处理中' : '保存任务' }}</button>
        </div>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.monitor, .dialog { min-width: 0; overflow-wrap: anywhere; border: 0; }
.section-head, .runbar, .segments { flex-wrap: wrap; }
.inline, .inline > *, .monitor-accounts li > * { min-width: 0; }
.danger { color: var(--danger); }
.danger:hover:not(:disabled) { color: var(--danger); background: color-mix(in srgb, var(--danger) 7%, var(--surface)); }
.monitor-summary { display: flex; flex-wrap: wrap; gap: 8px 16px; margin-bottom: 10px; }
.monitor-summary [role=status] { color: var(--primary); }
.filters { justify-content: space-between; }
.filters input { flex: 1 1 230px; max-width: 320px; }
.monitor-task { margin-top: 14px; background: var(--surface-alt); border-radius: 10px; padding: 12px; }
.monitor-task .section-head { margin-bottom: 6px; }
.monitor-task button:not(.text-button), .segments button { padding: 5px 9px; font-size: 13px; }
.task-info { gap: 4px 16px; margin-bottom: 10px; }
.monitor-accounts { list-style: none; padding: 0; margin: 8px 0 0; font-size: 13px; line-height: 1.5; }
.monitor-accounts li {
  display: grid; align-items: center; gap: 8px 14px; padding: 10px;
  grid-template-columns: minmax(0, 1.2fr) repeat(2, minmax(0, 1fr)) minmax(0, .7fr) auto;
  background: var(--surface); border-radius: 8px;
}
.monitor-accounts li + li { margin-top: 5px; }
.monitor-accounts .badge { max-width: 100%; white-space: normal; }
.result-link { display: inline-flex; max-width: 100%; flex-wrap: wrap; align-items: center; gap: 6px; padding: 0; text-align: left; }
.result-link:hover { text-decoration: underline; }
.dialog { color: var(--text); width: calc(100% - 24px); max-height: 90dvh; }
.dialog::backdrop { background: #0006; }
.monitor-delete { max-width: 480px; }
.monitor-editor { max-width: 960px; max-height: min(90dvh, 820px); padding-block: 0; overflow: hidden; }
.monitor-editor form { display: flex; flex-direction: column; max-height: inherit; }
.monitor-editor form > .section-head { position: static; padding-top: 12px; margin-bottom: 8px; }
.editor-body { min-height: 0; overflow: auto; padding: 5px; }
.monitor-editor :deep(.account-list) { max-height: none; }
.monitor-editor form > .alert { max-height: 90px; overflow: auto; margin: 4px 0; }
.monitor-editor .form-grid { grid-template-columns: repeat(auto-fit, minmax(min(230px, 100%), 1fr)); gap: 12px; margin: 14px 0; }
.monitor-editor label, .monitor-editor select, .monitor-editor input { min-width: 0; max-width: 100%; }
.monitor-editor .runbar { flex: none; margin-top: 6px; padding-block: 10px; gap: 8px; }
.monitor-editor .runbar .error { flex-basis: 100%; max-height: 20dvh; overflow-y: auto; margin: 0; }
.help p { margin: 0 0 10px; }
.help p:last-child { margin-bottom: 0; }
@media (max-width: 960px) {
  .monitor-accounts li { grid-template-columns: repeat(2, minmax(0, 1fr)) auto; }
  .account-control { grid-column: 3; grid-row: 1; }
}
@media (max-width: 600px) {
  .monitor-task, .monitor-accounts li { padding: 9px; }
  .monitor-accounts li { grid-template-columns: minmax(0, 1fr) auto; }
  .monitor-accounts li > div:not(.identity) { grid-column: 1 / -1; }
  .account-control { grid-column: 2; }
  .segments { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); width: 100%; }
  .filters input { max-width: 100%; }
  .monitor-delete { padding: 12px; }
  .monitor-editor { padding: 0 12px; }
  .monitor-editor .runbar button { padding-inline: 7px; font-size: 13px; }
}
</style>
