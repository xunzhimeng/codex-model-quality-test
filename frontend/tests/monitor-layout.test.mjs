import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import ts from 'typescript'

const require = createRequire(import.meta.url)
const vue = require('vue')
const { parse, compileScript } = require('vue/compiler-sfc')
const { renderToString } = require('vue/server-renderer')

function load(file, imports = {}) {
  let source = readFileSync(new URL(`../src/${file}`, import.meta.url), 'utf8')
  if (file.endsWith('.vue')) source = compileScript(parse(source).descriptor, { id: file, inlineTemplate: true }).content
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', code)(name => imports[name] || require(name), exports)
  return exports
}

const directory = load('directory.ts')
const picker = load('account-picker.ts', { './directory': directory })
const identity = load('AccountIdentity.vue')
const groupTags = load('GroupTags.vue')
const accountPicker = load('AccountPicker.vue', { './directory': directory, './account-picker': picker, './AccountIdentity.vue': identity, './GroupTags.vue': groupTags })
const record = { id: 'test', status: 'inconclusive', metrics: { failure: { kind: 'authentication', http_status: 401 }, attempt_count: 2 } }
const account = { id: 'a', name: '别称', email: 'example@test.invalid', groups: [{ id: 'g', name: '一组', enabled: true }], enabled: true, provider: 'openai', authentication_kind: 'oauth', probe_supported: true }
function task(name, scheduled, paused, ids = []) {
  return {
    id: name, name, availability: {}, state: {
      probe_version: 3, generation: 'v1', control_revision: 3, paused,
      settings: { scheduled, client_key_id: null, account_ids: ids, interval_minutes: 30, daily_max: 48, model: `model-${name}`, degradation_policy: 'confirm', confirmation_delay_seconds: 60 },
      accounts: { a: { last_result: record, action: 'unconfirmed', action_detail: '需核对处置' }, removed: { last_status: 'healthy' } },
    },
  }
}

async function panel({ accounts = [account], keys = [], questions = [], getGroups, settings = {}, groupError } = {}) {
  const tasks = [task('Alpha', true, false, ['a', 'removed']), task('Beta', true, true), task('Gamma', false, true)]
  tasks[0].state.last_error = '后台错误摘要'
  Object.assign(tasks[0].state.settings, settings)
  tasks[0].state.group_error = groupError
  const calls = [], events = []
  const api = { request: async (...args) => {
    calls.push(args)
    if (args[0] === 'monitor/groups') return getGroups()
    if (args[0] === 'models') return { models: ['key-model'] }
    return { tasks, defaults: { ...tasks[1].state.settings, model: '' }, control_revision: 4 }
  } }
  let mounted, tree
  const component = load('MonitorPanel.vue', {
    vue: { ...vue, onMounted: callback => { mounted = callback } }, './api': api,
    './models': load('models.ts', { './api': api }), './result': load('result.ts'), './directory': directory,
    './AccountIdentity.vue': identity, './AccountPicker.vue': accountPicker,
    './GroupTags.vue': groupTags, './GroupSummary.vue': load('GroupSummary.vue'), './dialog': load('dialog.ts'),
  }).default
  const render = component.setup({ accounts, keys, questions, catalogLoading: false }, { emit: (...args) => events.push(args) })
  await mounted()
  // 用真实模板渲染快照，直接触发对应控件的处理器，不依赖浏览器 DOM
  const html = () => renderToString(vue.createSSRApp({ render: () => (tree = render({}, [])) }))
  function* nodes(node) {
    yield node
    if (Array.isArray(node.children)) for (const child of node.children) yield* nodes(child)
  }
  const find = predicate => [...nodes(tree)].find(predicate).props
  const button = label => find(node => node.type === 'button' && (node.props?.['aria-label'] || node.children) === label)
  const segment = (group, label) => [...nodes(tree)].find(node => node.props?.['aria-label'] === group).children
    .find(node => (node.props?.['aria-label'] || node.children) === label).props
  const view = label => segment('监控展示方式', label)
  const scope = label => segment('监控范围', label)
  const monitorMode = label => segment('监控模式', label)
  const search = value => find(node => node.props?.type === 'search')['onUpdate:modelValue'](value)
  const submit = () => find(node => node.type === 'form').onSubmit({ preventDefault() {} })
  const checkbox = id => find(node => node.props?.type === 'checkbox' && node.props.value === id)
  const edit = async () => {
    await html()
    await button('编辑任务 Alpha').onClick({ currentTarget: null })
    return html()
  }
  return { html, button, view, scope, monitorMode, search, calls, events, tasks, find, submit, checkbox, edit }
}

test('进入监控页加载任务，状态计数互斥，搜索与状态筛选可组合并清除', async () => {
  const { html, button, search, calls } = await panel()
  const initial = await html()
  assert.deepEqual(calls, [['monitor']])
  for (const label of ['全部 3', '运行中 1', '已暂停 1', '未启用 1']) assert.ok(initial.includes(label))
  for (const query of [' ALPHA ', 'model-alpha', '一组', 'example@', 'removed']) {
    search(query)
    const filtered = await html()
    assert.match(filtered, /Alpha/)
    assert.doesNotMatch(filtered, /Beta|Gamma/)
  }
  button('已暂停 1').onClick()
  assert.match(await html(), /暂无匹配的任务/)
  button('清除筛选').onClick()
  assert.match(await html(), /Beta/)
  await button('刷新状态').onClick()
  assert.deepEqual(calls, [['monitor'], ['monitor']])
})

test('按账号查看时默认展开，展示处置与真实错误，仅保留记录的结果能打开详情', async () => {
  const { html, button, events, view } = await panel()
  await html()
  view('按账号').onClick()
  const page = await html()
  assert.match(page, /<details open>/)
  for (const text of ['后台错误摘要', '别称', '一组', '停用未确认', '需核对处置', 'HTTP 401 · 认证失败', '共 2 次尝试', '未发现降级']) assert.ok(page.includes(text), text)
  assert.equal(page.match(/的测试详情/g)?.length, 1)
  button('别称 的测试详情：HTTP 401 · 认证失败').onClick()
  assert.deepEqual(events, [['detail', record]])
})

test('任务和账号暂停使用各自的控制范围，关闭任务不能暂停', async () => {
  const { html, button, calls } = await panel()
  await html()
  assert.ok(button('继续任务 Gamma').disabled)
  for (const [label, id] of [['暂停监控 Alpha / 别称', 'a'], ['暂停任务 Alpha', null]]) {
    await button(label).onClick()
    assert.deepEqual(calls.at(-1), ['monitor/control', { task_id: 'Alpha', account_id: id, paused: true, expected_generation: 'v1', expected_control_revision: 3 }])
    assert.match(await html(), /已暂停，复测命中清零/)
  }
})

test('编辑保留移除账号提示，选择变更只写入草稿，保存带原任务版本', async () => {
  const { html, button, find, tasks, calls } = await panel()
  await html()
  await button('编辑任务 Alpha').onClick({ currentTarget: null })
  assert.match(await html(), /已从宿主移除/)
  find(node => node.type === accountPicker.default)['onUpdate:modelValue'](['a'])
  assert.deepEqual(tasks[0].state.settings.account_ids, ['a', 'removed'])
  await find(node => node.type === 'form').onSubmit({ preventDefault() {} })
  const [route, body] = calls.at(-1)
  assert.equal(route, 'monitor')
  assert.equal(body.expected_generation, 'v1')
  assert.deepEqual(body.settings.account_ids, ['a'])
  assert.match(await html(), /已保存，复测命中清零/)
})

const group = account.groups[0]
const second = { id: 'second', name: '二组', enabled: true }
const empty = { id: 'empty', name: '空分组', enabled: true }
const disabled = { id: 'off', name: '旧分组', enabled: false }
const getGroups = () => ({ groups: [group, second, empty, disabled] })

test('固定账号编辑不请求分组，切换后可选择空组并显式清空固定名单', async () => {
  const { edit, html, button, scope, checkbox, calls, submit } = await panel({ getGroups })
  await edit()
  assert.deepEqual(calls, [['monitor']])
  await scope('按分组').onClick()
  assert.match(await html(), /空分组/)
  assert.deepEqual(calls.at(-1), ['monitor/groups'])
  assert.ok(button('保存任务').disabled)
  assert.ok(checkbox('off').disabled)
  checkbox('empty')['onUpdate:modelValue'](['empty'])
  assert.match(await html(), /预计监控 0 个账号/)
  assert.equal(button('保存任务').disabled, false)
  await submit()
  const { settings } = calls.at(-1)[1]
  assert.deepEqual(settings.account_ids, [])
  assert.deepEqual(settings.group_ids, ['empty'])
  assert.deepEqual(settings.excluded_account_ids, [])
})

test('多分组只计去重后的启用 OAuth 账号，单独排除不修改同步快照，快捷关闭不回传同步成员', async () => {
  const accounts = [
    { ...account, groups: [group, second] }, { ...account, id: 'b', groups: [second], probe_supported: false },
    { ...account, id: 'c', enabled: false }, { ...account, id: 'd', provider: 'other' }, { ...account, id: 'e', authentication_kind: 'key' },
  ]
  const settings = { group_ids: ['g', 'second'], account_ids: ['a'], excluded_account_ids: ['gone'] }
  const { html, button, edit, checkbox, submit, calls, tasks } = await panel({ accounts, getGroups, settings, groupError: '分组同步失败，本任务未执行' })
  const page = await html()
  assert.match(page, /上次同步 1 个账号/)
  assert.match(page, /分组同步失败，本任务未执行/)
  await button('关闭任务 Alpha').onClick()
  assert.deepEqual(calls.at(-1)[1].settings.account_ids, [])
  assert.deepEqual(calls.at(-1)[1].settings.group_ids, settings.group_ids)
  assert.match(await edit(), /预计监控 2 个账号/)
  checkbox('gone')['onUpdate:modelValue']([])
  await html()
  checkbox('b')['onUpdate:modelValue'](['b'])
  assert.match(await html(), /预计监控 1 个账号/)
  await submit()
  const saved = calls.at(-1)[1].settings
  assert.deepEqual(saved.account_ids, [])
  assert.deepEqual(saved.excluded_account_ids, ['b'])
  assert.deepEqual(tasks[0].state.settings.account_ids, ['a'])
  assert.deepEqual(tasks[0].state.settings.excluded_account_ids, ['gone'])
})

test('失效分组允许移除，切回固定账号显式清除分组与排除名单', async () => {
  const { edit, html, button, checkbox, find, calls, submit } = await panel({ getGroups, settings: { group_ids: ['g', 'off', 'missing'], excluded_account_ids: ['a'] } })
  await edit()
  assert.ok(button('保存任务').disabled)
  for (const id of ['off', 'missing']) assert.equal(checkbox(id).disabled, false)
  checkbox('off')['onUpdate:modelValue'](['g'])
  await html()
  assert.equal(button('保存任务').disabled, false)
  await button('固定账号').onClick()
  await html()
  find(node => node.type === accountPicker.default)['onUpdate:modelValue'](['a'])
  await submit()
  const saved = calls.at(-1)[1].settings
  assert.deepEqual(saved.group_ids, [])
  assert.deepEqual(saved.excluded_account_ids, [])
  assert.deepEqual(saved.account_ids, ['a'])
})

test('分组加载中可以切换固定账号，过期失败不覆盖当前目录', async () => {
  let rejectFirst
  const first = new Promise((_, reject) => { rejectFirst = reject })
  let attempts = 0
  const { edit, html, button, scope } = await panel({ getGroups: () => ++attempts === 1 ? first : getGroups() })
  await edit()
  const pending = scope('按分组').onClick()
  assert.match(await html(), /正在加载分组/)
  assert.ok(button('保存任务').disabled)
  await button('固定账号').onClick()
  await html()
  assert.equal(button('保存任务').disabled, false)
  await scope('按分组').onClick()
  rejectFirst(new Error('过期错误'))
  await pending
  const page = await html()
  assert.match(page, /空分组/)
  assert.doesNotMatch(page, /过期错误/)
})

test('不截断超限成员，排除到 50 人后可保存，分组与排除名单各限 50', async () => {
  const accounts = Array.from({ length: 51 }, (_, i) => ({ ...account, id: `account-${i}` }))
  const groups = Array.from({ length: 50 }, (_, i) => ({ ...group, id: `group-${i}` }))
  const { edit, html, checkbox, button, submit, calls } = await panel({ accounts, settings: { group_ids: ['g', ...groups.slice(1).map(g => g.id)] }, getGroups: () => ({ groups: [group, ...groups] }) })
  assert.match(await edit(), /预计监控 51 个账号/)
  assert.ok(checkbox('group-0').disabled)
  assert.ok(button('保存任务').disabled)
  const beforeSubmit = calls.length
  await submit()
  assert.equal(calls.length, beforeSubmit)
  checkbox('account-0')['onUpdate:modelValue'](['account-0'])
  assert.match(await html(), /预计监控 50 个账号/)
  assert.equal(button('保存任务').disabled, false)
  checkbox('account-0')['onUpdate:modelValue'](accounts.slice(1).map(a => a.id))
  await html()
  assert.ok(checkbox('account-0').disabled)
  assert.equal(checkbox('account-1').disabled, false)
})

test('创建任务时分组请求失败可重试，目录恢复后重新校验选择', async () => {
  let failed = true
  const { html, button, scope, calls, checkbox } = await panel({ getGroups: () => {
    if (failed) throw new Error('目录暂不可用')
    return getGroups()
  } })
  await html()
  await button('创建任务').onClick({ currentTarget: null })
  await html()
  assert.deepEqual(calls, [['monitor']])
  await scope('按分组').onClick()
  assert.match(await html(), /目录暂不可用/)
  assert.ok(button('保存任务').disabled)
  failed = false
  await button('重试').onClick()
  assert.doesNotMatch(await html(), /目录暂不可用/)
  assert.ok(button('保存任务').disabled)
  checkbox('g')['onUpdate:modelValue'](['g'])
  await html()
  assert.equal(button('保存任务').disabled, false)
})

function summaries(page) {
  return [...page.matchAll(/<summary class="group-summary"[^>]*>(.*?)<\/summary>/gs)]
    .map(match => match[1].replace(/<[^>]+>/g, ' ').trim().replace(/\s+/g, ' '))
}

test('默认按 CPR 分组逐组统计，看账号时跨组成员只显示一次，控制和详情仍指向原账号', async () => {
  const accounts = [{ ...account, groups: [group, second] }, { ...account, id: 'b', name: '乙' }, { ...account, id: 'c', name: '丙', groups: [second] }]
  const { html, view, button, calls, tasks, events, find } = await panel({ accounts, settings: { account_ids: ['a', 'b', 'c'] } })
  const degraded = { ...record, status: 'degraded' }
  tasks[0].state.accounts = {
    a: { last_result: degraded },
    b: { last_result: { ...record, metrics: { failure: { kind: 'quota_exhausted', http_status: 429 } } } },
    c: { last_result: { ...record, metrics: { failure: { kind: 'rate_limited', http_status: 429 } } } },
  }
  const page = await html()
  assert.equal(view('按分组')['aria-pressed'], true)
  assert.deepEqual(summaries(page), ['一组 2 个账号 疑似降级 1 额度不足 1', '二组 2 个账号 疑似降级 1 额度不足 0'])
  assert.equal(page.match(/暂停监控 Alpha \/ 别称/g)?.length, 2)
  const filter = find(node => node.type === groupTags.default)['onUpdate:modelValue']
  filter('second')
  assert.deepEqual(summaries(await html()), ['二组 2 个账号 疑似降级 1 额度不足 0'])
  view('按账号').onClick()
  assert.doesNotMatch(await html(), /暂停监控 Alpha \/ 乙|Beta|Gamma/)
  assert.deepEqual(tasks[0].state.settings.account_ids, ['a', 'b', 'c'])
  filter('')
  const flat = await html()
  assert.deepEqual(summaries(flat), [])
  assert.equal(flat.match(/暂停监控 Alpha \/ 别称/g)?.length, 1)
  assert.deepEqual(calls, [['monitor']])
  button('别称 的测试详情：疑似降级').onClick()
  assert.deepEqual(events, [['detail', degraded]])
  await button('暂停监控 Alpha / 别称').onClick()
  assert.equal(calls.at(-1)[1].account_id, 'a')
})

test('动态任务仅列出选中的分组及空组，记录移除后仍按额度等待状态计数', async () => {
  const accounts = [{ ...account, groups: [group, second] }]
  const { html, view, calls, tasks, search } = await panel({ accounts, getGroups, settings: { group_ids: ['g', 'empty'] } })
  tasks[0].state.accounts.a = { quota_wait: { since_ms: 1 }, last_status: 'inconclusive' }
  tasks[0].availability.a = { status: '等待额度恢复', next_allowed_ms: null }
  await vue.nextTick()
  const page = await html()
  assert.deepEqual(summaries(page), ['一组 1 个账号 疑似降级 0 额度不足 1', '空分组 0 个账号 疑似降级 0 额度不足 0'])
  assert.deepEqual(calls, [['monitor'], ['monitor/groups']])
  assert.match(page, /等待额度恢复/)
  assert.match(page, /class="badge failed">额度不足/)
  assert.doesNotMatch(page, /别称 的测试详情/)
  search('空分组')
  assert.match(await html(), /Alpha/)
  view('按账号').onClick()
  assert.match(await html(), /暂停监控 Alpha \/ removed/)
})

test('空组名称补查失败时保留任务和 ID，刷新后不采用旧请求的迟到结果', async () => {
  let resolveFirst, attempts = 0
  const first = new Promise(resolve => { resolveFirst = resolve })
  const { html, button } = await panel({ settings: { group_ids: ['empty'], account_ids: [] }, getGroups: () => {
    attempts++
    if (attempts === 1) return first
    if (attempts === 2) throw new Error('目录暂不可用')
    return getGroups()
  } })
  await html()
  await button('刷新状态').onClick()
  await vue.nextTick()
  const failed = await html()
  assert.match(failed, /目录暂不可用/)
  assert.deepEqual(summaries(failed), ['empty 0 个账号 疑似降级 0 额度不足 0'])
  assert.equal(button('编辑任务 Alpha').disabled, false)
  await button('刷新状态').onClick()
  resolveFirst({ groups: [{ ...empty, name: '过期名称' }] })
  await new Promise(resolve => setImmediate(resolve))
  const latest = await html()
  assert.doesNotMatch(latest, /目录暂不可用|过期名称/)
  assert.deepEqual(summaries(latest), ['空分组 0 个账号 疑似降级 0 额度不足 0'])
})


test('固定任务只显示任务所用 Key，隐藏 ALL 不影响去重和账号操作', async () => {
  const all = { id: 'test', name: 'ALL', enabled: true }
  const accounts = [{ ...account, groups: [group, all] }, { ...account, id: 'b', name: '乙', groups: [all] }]
  const keys = [{ id: 'selected', name: '全部测试', enabled: true }, { id: 'unused', name: '其他密钥', enabled: true }]
  const { html, view, calls, button } = await panel({ accounts, keys, settings: { account_ids: ['a', 'b'], client_key_id: 'selected' } })
  const page = await html()
  assert.deepEqual(summaries(page), ['未分组 1 个账号 疑似降级 0 额度不足 0', '一组 1 个账号 疑似降级 0 额度不足 0'])
  assert.match(page, /固定账号 · 2 个账号/)
  assert.equal(page.match(/全部测试/g)?.length, 1)
  assert.doesNotMatch(page, /其他密钥|ALL/)
  view('按账号').onClick()
  assert.doesNotMatch(await html(), /ALL/)
  await button('暂停监控 Alpha / 乙').onClick()
  assert.equal(calls.at(-1)[1].account_id, 'b')
})

test('显式选择 ALL 的动态任务保留独有成员和编辑范围，隐藏空测试组不会误报未配置', async () => {
  const all = { id: 'test', name: 'ALL', enabled: true }
  const accounts = [{ ...account, groups: [group, all] }, { ...account, id: 'b', name: '乙', groups: [all] }]
  const settings = { account_ids: ['a', 'b'], group_ids: ['test', 'g'] }
  const { html, edit, submit, calls } = await panel({ accounts, getGroups: () => ({ groups: [all, group] }), settings })
  const page = await html()
  assert.deepEqual(summaries(page).sort(), ['一组 1 个账号 疑似降级 0 额度不足 0', '其他账号 1 个账号 疑似降级 0 额度不足 0'].sort())
  assert.doesNotMatch(page, />ALL</)
  assert.match(await edit(), />ALL</)
  await submit()
  assert.deepEqual(calls.at(-1)[1].settings.group_ids, ['test', 'g'])
  const emptyTask = await panel({ accounts: [], settings: { account_ids: [], group_ids: ['test'] }, getGroups: () => ({ groups: [all] }) })
  await vue.nextTick()
  assert.deepEqual(summaries(await emptyTask.html()), ['其他账号 0 个账号 疑似降级 0 额度不足 0'])
})


test('新建优先全部测试，否则默认内部，可直接保存实际模型和显式空 Key', async () => {
  for (const keys of [[], [{ id: 'all', name: '全部测试', enabled: true }]]) {
    const { html, button, calls, find, submit } = await panel({ keys })
    await html()
    await button('创建任务').onClick({ currentTarget: null })
    await html()
    find(node => node.props?.['aria-label'] === '任务名称')['onUpdate:modelValue']('test')
    if (keys.length) {
      assert.deepEqual(calls.at(-1), ['models', { client_key_id: 'all' }])
      const key = find(node => node.props?.['aria-label'] === '监控客户端Key')
      key['onUpdate:modelValue'](null)
      key.onChange()
    } else assert.deepEqual(calls, [['monitor']])
    assert.match(await html(), /gpt-6.1-terra/)
    find(node => node.type === 'input' && node.props?.['aria-label'] === '监控模型')['onUpdate:modelValue']('custom')
    await submit()
    assert.equal(calls.at(-1)[1].settings.client_key_id, null)
    assert.equal(calls.at(-1)[1].settings.model, 'custom')
  }
})

test('编辑明确保留内部模型，不将已停用或缺失的 Key 当作内部', async () => {
  const { html, edit, submit, calls } = await panel({ keys: [{ id: 'all', name: '全部测试', enabled: true }] })
  assert.match(await html(), /系统内部通道（不绑定 Key）/)
  await edit()
  await submit()
  assert.equal(calls.at(-1)[1].settings.client_key_id, null)
  assert.equal(calls.at(-1)[1].settings.model, 'model-Alpha')
  for (const [keys, id] of [[[], 'old'], [[{ id: 'old', enabled: false }], 'old'], [[], undefined]]) {
    const old = await panel({ keys, settings: { client_key_id: id } })
    assert.match(await old.edit(), /原 Key 不可用/)
    await old.submit()
    assert.deepEqual(old.calls, [['monitor']])
  }
})

test('删除提示区分在途、隔离、待确认与停用未确认，提交仅携带原有版本信息', async () => {
  const { html, button, calls } = await panel()
  await html()
  await button('删除任务 Alpha').onClick({ currentTarget: null })
  assert.match(await html(), /在途.*隔离中.*待确认.*不可删除.*停用结果未确认.*宿主确认对应账号已删除/)
  await button('确认删除').onClick()
  assert.deepEqual(calls.at(-1), ['monitor/delete', { task_id: 'Alpha', expected_generation: 'v1', expected_control_revision: 3 }])
})


test('旧无 Key 任务不能通过快捷启用切换内部通道，需手动选择并保存', async () => {
  const { tasks, html, edit, submit, calls, button, find } = await panel()
  tasks[0].state.probe_version = 2
  tasks[0].state.settings.scheduled = false
  await html()
  await button('启用任务 Alpha').onClick()
  assert.deepEqual(calls, [['monitor']])
  assert.match(await edit(), /请选择探针通道/)
  await submit()
  assert.deepEqual(calls, [['monitor']])
  const select = find(node => node.props?.['aria-label'] === '监控客户端Key')
  select['onUpdate:modelValue'](null); select.onChange()
  await submit()
  assert.equal(calls.at(-1)[1].settings.client_key_id, null)
})

test('监控编辑器支持切换问答巡检模式、选择题目与思考强度并纳入 SIWC 账号', async () => {
  const siwc = { ...account, id: 'siwc-1', name: 'SIWC主力', authentication_kind: 'siwc', probe_supported: false, question_supported: true }
  const keys = [{ id: 'k1', name: '全部测试', enabled: true }]
  const questions = [{ id: 'candy', title: '糖果最坏情形', category: '组合', prompt: 'p', answer: '21' }, { id: 'crt', title: '同余约束', category: '数学', prompt: 'p', answer: '23' }]
  const { html, button, scope, monitorMode, find, submit, calls } = await panel({
    accounts: [account, siwc], keys, questions, getGroups,
    settings: { mode: 'question', question_id: 'candy', effort: 'high', client_key_id: 'k1', account_ids: ['a', 'siwc-1'], model: 'key-model' },
  })
  const overview = await html()
  assert.match(overview, /问答巡检/)
  assert.match(overview, /题目：糖果最坏情形/)
  assert.match(overview, /思考强度：高/)
  assert.match(overview, /SIWC/)

  await button('创建任务').onClick({ currentTarget: null })
  await html()
  find(node => node.props?.['aria-label'] === '任务名称')['onUpdate:modelValue']('SIWC巡检')
  monitorMode('问答巡检 (支持 OAuth / SIWC)').onClick()
  const qEditor = await html()
  assert.match(qEditor, /巡检题目/)
  assert.match(qEditor, /巡检思考强度/)
  assert.doesNotMatch(qEditor, /启用自动停用账号/)
  find(node => node.props?.['aria-label'] === '巡检题目')['onUpdate:modelValue']('crt')
  find(node => node.props?.['aria-label'] === '巡检思考强度')['onUpdate:modelValue']('high')
  await scope('按分组').onClick()
  await html()
  find(node => node.props?.type === 'checkbox' && node.props.value === 'g')['onUpdate:modelValue'](['g'])
  assert.match(await html(), /预计监控 2 个账号/)
  // 切回门票探针后，按分组预览应排除 SIWC，仅计 OAuth 账号
  monitorMode('门票探针 (仅 OAuth)').onClick()
  assert.match(await html(), /预计监控 1 个账号/)
  monitorMode('问答巡检 (支持 OAuth / SIWC)').onClick()
  await html()
  find(node => node.props?.['aria-label'] === '巡检题目')['onUpdate:modelValue']('crt')
  find(node => node.props?.['aria-label'] === '巡检思考强度')['onUpdate:modelValue']('high')
  await submit()
  const saved = calls.at(-1)[1].settings
  assert.equal(saved.mode, 'question')
  assert.equal(saved.question_id, 'crt')
  assert.equal(saved.effort, 'high')
  assert.equal(saved.auto_disable, false)
  assert.equal(saved.client_key_id, 'k1')
  assert.deepEqual(saved.group_ids, ['g'])
})
