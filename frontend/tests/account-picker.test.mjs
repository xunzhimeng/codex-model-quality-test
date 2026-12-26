import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import ts from 'typescript'
import { createSSRApp } from 'vue'
import { renderToString } from 'vue/server-renderer'
import { compileScript, parse } from 'vue/compiler-sfc'

const require = createRequire(import.meta.url)
function load(file, imports = {}) {
  let source = readFileSync(new URL(`../src/${file}`, import.meta.url), 'utf8')
  if (file.endsWith('.vue')) {
    source = compileScript(parse(source).descriptor, { id: file, inlineTemplate: true }).content
  }
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', code)(name => imports[name] || require(name), exports)
  return exports
}
const directory = load('directory.ts')
const picker = load('account-picker.ts', { './directory': directory })
const { accountOptions, filterOptions, updateSelection } = picker
const tags = load('GroupTags.vue')
const AccountPicker = load('AccountPicker.vue', {
  './GroupTags.vue': tags,
  './AccountIdentity.vue': load('AccountIdentity.vue'), './directory': directory, './account-picker': picker,
}).default

function account(id, overrides = {}) {
  return { id, name: id, groups: [], provider: 'openai', authentication_kind: 'oauth', enabled: true, probe_supported: true, proxy_configured: false, ...overrides }
}

test('分组快捷按钮与下拉框联动，只改变可见账号，不修改已选账号', async () => {
  const group = { id: 'g', name: '很长的组名'.repeat(16), enabled: true }
  const accounts = [account('in-group', { groups: [group] }), account('outside')]
  const events = []
  const render = AccountPicker.setup({ accounts, mode: 'probe', modelValue: ['outside'] }, { emit: (...args) => events.push(args) })
  let tree
  const html = () => renderToString(createSSRApp({ render: () => (tree = render({}, [])) }))
  function* nodes(node) {
    yield node
    if (Array.isArray(node.children)) for (const child of node.children) yield* nodes(child)
  }
  function click(name) {
    const props = [...nodes(tree)].find(node => node.type === tags.default).props
    const buttons = tags.default.setup({ ...props, ungrouped: true }, { emit: (_, value) => props['onUpdate:modelValue'](value) })
    const button = [...nodes(buttons({}, []))].find(node => node.type === 'button' && node.children === name)
    assert.equal(button.props.type, 'button')
    button.props.onClick()
  }
  assert.match(await html(), /aria-pressed="true">全部</)
  click(group.name)
  const filtered = await html()
  assert.ok(filtered.includes(`title="${group.name}"`))
  assert.match(filtered, /value="in-group"/)
  assert.doesNotMatch(filtered, /value="outside"/)
  const select = [...nodes(tree)].find(node => node.type === 'select')
  assert.equal(select.dirs[0].value, group.id)
  select.props['onUpdate:modelValue']('ungrouped')
  assert.match(await html(), /aria-pressed="true">未分组</)
  click('全部')
  assert.match(await html(), /value="outside" checked/)
  assert.deepEqual(events, [])
})

test('跨分组追加时保留原选择，取消只影响筛选内账号', () => {
  const group = { id: 'a', name: '第一组', enabled: true }
  const accounts = [account('ID-1', { name: '甲', email: 'alpha@example.test', groups: [group] }), account('other')]
  const selected = new Set(['other'])
  const options = accountOptions(accounts, selected, 'question')
  for (const query of ['甲', ' ALPHA ', '第一组', 'id-1']) {
    const matches = filterOptions(options, query, 'a')
    assert.deepEqual(updateSelection(selected, matches, true, 'question'), ['other', 'ID-1'])
  }
  const both = new Set(['other', 'ID-1'])
  assert.deepEqual(updateSelection(both, filterOptions(options, '', 'ungrouped'), false, 'question'), ['ID-1'])
  assert.deepEqual([...both], ['other', 'ID-1'])
})

test('按模式限制新增，停用账号和移除账号仍可取消', () => {
  const accounts = [account('valid'), account('off', { enabled: false }), account('expired', { probe_supported: false }), account('key', { authentication_kind: 'api_key', probe_supported: false })]
  for (const mode of ['question', 'probe', 'monitor']) {
    const selected = new Set(['removed', 'off'])
    const options = accountOptions(accounts, selected, mode)
    assert.deepEqual(updateSelection(selected, options, true, mode), mode === 'question' ? ['removed', 'off', 'valid', 'expired', 'key'] : ['removed', 'off', 'valid'])
    const kept = filterOptions(options, 'REMOVED', '')
    assert.deepEqual(updateSelection(selected, kept, false, mode), ['off'])
    assert.deepEqual(updateSelection(selected, options, false, mode), [])
    assert.deepEqual(updateSelection(new Set(), options, true, mode), mode === 'question' ? ['valid', 'expired', 'key'] : ['valid'])
  }
})

test('监控按剩余额度追加，已选无效账号也占名额，单选不能突破上限', () => {
  const accounts = Array.from({ length: 60 }, (_, i) => account(String(i)))
  const selected = new Set(['missing', '1', ...accounts.slice(10, 57).map(a => a.id)])
  const options = accountOptions(accounts, selected, 'monitor')
  const full = updateSelection(selected, options, true, 'monitor')
  assert.deepEqual(full, [...selected, '0'])
  assert.deepEqual(updateSelection(new Set(full), options.slice(-1), true, 'monitor'), full)
  assert.deepEqual(updateSelection(new Set(full), options.slice(0, 1), false, 'monitor'), full.slice(1))
})

test('数千个账号仅渲染首屏分页，批量选择覆盖全部匹配账号', async () => {
  const accounts = Array.from({ length: 3000 }, (_, i) => account(`user-${i}`, { proxy_configured: i === 1 }))
  const html = await renderToString(createSSRApp(AccountPicker, { accounts, mode: 'probe', modelValue: [] }))
  assert.match(html, /user-0/)
  assert.match(html, /账号代理/)
  assert.match(html, /服务器直连/)
  assert.match(html, /下一页/)
  assert.doesNotMatch(html, /user-2999/)
  const options = accountOptions(accounts, new Set(), 'probe')
  assert.equal(updateSelection(new Set(), filterOptions(options, 'user', ''), true, 'probe').length, 3000)
})

test('SIWC 账号显示独立徽章，在探针与门票监控禁用，在题目与问答巡检可用', async () => {
  const oauth = account('acct-oauth', { name: 'OAuth号', authentication_kind: 'oauth', probe_supported: true, question_supported: true })
  const siwc = account('acct-siwc', { name: 'SIWC号', authentication_kind: 'siwc', probe_supported: false, question_supported: true })
  const apiKey = account('acct-key', { name: 'Key号', authentication_kind: 'api_key', probe_supported: false, question_supported: false })
  const accounts = [oauth, siwc, apiKey]

  const probeHtml = await renderToString(createSSRApp(AccountPicker, { accounts, mode: 'probe', modelValue: [] }))
  assert.match(probeHtml, /auth-oauth">OAuth</)
  assert.match(probeHtml, /auth-siwc">SIWC</)
  assert.match(probeHtml, /SIWC 走官方 Responses API/)
  assert.deepEqual(updateSelection(new Set(), accountOptions(accounts, new Set(), 'probe'), true, 'probe'), ['acct-oauth'])

  const monitorProbeHtml = await renderToString(createSSRApp(AccountPicker, { accounts, mode: 'monitor', modelValue: [] }))
  assert.match(monitorProbeHtml, /auth-siwc">SIWC</)
  assert.match(monitorProbeHtml, /门票探针仅支持 OAuth/)
  assert.deepEqual(updateSelection(new Set(), accountOptions(accounts, new Set(), 'monitor'), true, 'monitor'), ['acct-oauth'])

  const monitorQuestionHtml = await renderToString(createSSRApp(AccountPicker, { accounts, mode: 'monitor_question', modelValue: [] }))
  assert.match(monitorQuestionHtml, /auth-siwc">SIWC</)
  assert.doesNotMatch(monitorQuestionHtml, /服务器直连|账号代理/)
  assert.deepEqual(updateSelection(new Set(), accountOptions(accounts, new Set(), 'monitor_question'), true, 'monitor_question'), ['acct-oauth', 'acct-siwc'])
  assert.deepEqual(updateSelection(new Set(), accountOptions(accounts, new Set(), 'question'), true, 'question'), ['acct-oauth', 'acct-siwc', 'acct-key'])
})
