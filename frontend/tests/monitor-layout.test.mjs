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
const accountPicker = load('AccountPicker.vue', { './directory': directory, './account-picker': picker, './AccountIdentity.vue': identity })
const record = { id: 'test', status: 'inconclusive', metrics: { failure: { kind: 'authentication', http_status: 401 }, attempt_count: 2 } }
const account = { id: 'a', name: '别称', email: 'example@test.invalid', groups: [{ id: 'g', name: '一组', enabled: true }], enabled: true, provider: 'openai', authentication_kind: 'oauth', probe_supported: true }
function task(name, scheduled, paused, ids = []) {
  return {
    id: name, name, availability: {}, state: {
      generation: 'v1', control_revision: 3, paused,
      settings: { scheduled, account_ids: ids, interval_minutes: 30, daily_max: 48, model: `model-${name}`, degradation_policy: 'confirm', confirmation_delay_seconds: 60 },
      accounts: { a: { last_result: record, action: 'unconfirmed', action_detail: '需核对处置' }, removed: { last_status: 'healthy' } },
    },
  }
}

async function panel() {
  const tasks = [task('Alpha', true, false, ['a', 'removed']), task('Beta', true, true), task('Gamma', false, true)]
  tasks[0].state.last_error = '后台错误摘要'
  const calls = [], events = []
  const api = { request: async (...args) => { calls.push(args); return { tasks, control_revision: 4 } } }
  let mounted, tree
  const component = load('MonitorPanel.vue', {
    vue: { ...vue, onMounted: callback => { mounted = callback } }, './api': api,
    './models': load('models.ts', { './api': api }), './result': load('result.ts'), './directory': directory,
    './AccountIdentity.vue': identity, './AccountPicker.vue': accountPicker,
  }).default
  const render = component.setup({ accounts: [account], keys: [] }, { emit: (...args) => events.push(args) })
  await mounted()
  // 用真实模板渲染快照，直接触发对应控件的处理器，不依赖浏览器 DOM
  const html = () => renderToString(vue.createSSRApp({ render: () => (tree = render({}, [])) }))
  function* nodes(node) {
    yield node
    if (Array.isArray(node.children)) for (const child of node.children) yield* nodes(child)
  }
  const find = predicate => [...nodes(tree)].find(predicate).props
  const button = label => find(node => node.type === 'button' && (node.children === label || node.props?.['aria-label'] === label))
  const search = value => find(node => node.props?.type === 'search')['onUpdate:modelValue'](value)
  return { html, button, search, calls, events, tasks, find }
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

test('账号默认展开，展示处置与真实错误，仅保留记录的结果能打开详情', async () => {
  const { html, button, events } = await panel()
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
