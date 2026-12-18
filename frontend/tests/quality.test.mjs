import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import test from 'node:test'
import ts from 'typescript'
import { createSSRApp, reactive, nextTick } from 'vue'
import { renderToString } from 'vue/server-renderer'
import { compileScript, parse } from 'vue/compiler-sfc'

const require = createRequire(import.meta.url)
const read = name => readFileSync(new URL(`../src/${name}`, import.meta.url), 'utf8')
function load(source, imports = {}) {
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', code)(name => imports[name] || require(name), exports)
  return exports
}
const result = load(read('result.ts'))
const directory = load(read('directory.ts'))
const quality = load(read('quality.ts'), { './result': result, './directory': directory })
const { descriptor } = parse(read('QualityView.vue'))
const component = file => load(compileScript(parse(read(file)).descriptor, { id: file, inlineTemplate: true }).content)
const imports = {
  './quality': quality, './directory': directory, './AccountIdentity.vue': component('AccountIdentity.vue'),
  './GroupTags.vue': component('GroupTags.vue'), './GroupSummary.vue': component('GroupSummary.vue'),
}
const view = load(compileScript(descriptor, { id: 'quality' }).content, imports).default
const QualityView = load(compileScript(descriptor, { id: 'quality', inlineTemplate: true }).content, imports).default
const viewProps = fields => reactive({ loading: false, hiddenIds: new Set(), changingId: '', actionsDisabled: false, ...fields })
const probe = (id, status, fields = {}) => ({
  id, status, mode: 'probe', account_id: 'a', account_name: '旧账号', model: 'Model-X', metrics: {}, ...fields,
})

test('首页按账号和模型显示最新探针，轨迹只保留最近八次并由旧到新排列', () => {
  const probes = Array.from({ length: 10 }, (_, id) => probe(id, id ? 'healthy' : 'running'))
  const rows = quality.qualityRows('home', [probe(10, 'wrong', { mode: 'question' }), ...probes,
    probe(11, 'healthy', { account_id: 'b' }), probe(12, 'degraded', { model: 'Model-Y' })])
  assert.deepEqual(rows.map(row => row.record.id), [0, 11, 12])
  assert.equal(rows[0].result.label, '结果未确认')
  assert.deepEqual(rows[0].trail.map(point => point.id), [7, 6, 5, 4, 3, 2, 1, 0])
})

test('报错只按最终状态选取，不从答错、疑似降级、未确认或早期失败推断', () => {
  const metrics = { source: 'scheduled', failure: { kind: 'rate_limited', http_status: 429 }, attempt_count: 2 }
  const records = ['healthy', 'degraded', 'wrong', 'correct', 'running', 'completed', 'interrupted', 'skipped', 'inconclusive']
    .map(status => probe(status, status, { metrics }))
  records.push(probe('test', 'failed', { mode: 'question' }))
  const rows = quality.qualityRows('errors', records)
  assert.deepEqual(rows.map(row => row.record.id), ['inconclusive', 'test'])
  assert.equal(rows[0].result.label, 'HTTP 429 · 上游限流')
  assert.equal(rows[0].result.state, 'inconclusive')
  assert.equal(rows[1].source, 'unknown')
  assert.equal(rows[1].result.label, '调用失败')
  const [legacy] = quality.qualityRows('errors', [probe('legacy', 'failed', { mode: 'question', detail: '模型调用失败，HTTP 403，安全摘要' })])
  assert.equal(legacy.result.label, 'HTTP 403')
  assert.equal(quality.matchesQuality(legacy, '403'), true)
  assert.equal(quality.qualityRows('home', records)[0].result.label, '未发现降级')
})

test('搜索和原因摘要不含自由文本、回答、Key 或原始指标', () => {
  const secret = 'private-value'
  const [row] = quality.qualityRows('errors', [probe(1, 'failed', {
    detail: secret, answer: secret, metrics: { client_key_id: secret, failure: { kind: 'unknown', message: secret } },
  })])
  assert.equal(quality.matchesQuality(row, secret), false)
  assert.equal(quality.matchesQuality(row, '  MODEL-x '), true)
  assert.equal(quality.matchesQuality(row, '旧账号'), true)
  assert.equal(row.result.label, '调用失败')
  assert.equal(quality.qualityResult(probe(4, 'inconclusive', { detail: `timeout ${secret}` })).label, '请求超时')
  assert.equal(quality.qualityResult(probe(2, 'inconclusive', { detail: `失败 ${secret}` })).label, '未取得判定')
  assert.equal(quality.qualityResult(probe(3, 'failed', { metrics: { failure: { kind: 'timeout', message: secret } } })).label, '请求超时')
})

test('筛选与计数使用同一批最新结果，切换至报错页恢复全部保留记录', async () => {
  const props = viewProps({ page: 'home', accounts: [
    { id: 'a', groups: [{ id: 'group', name: '甲' }], email: 'test@example.com' }, { id: 'b', groups: [] },
  ], records: [probe(1, 'healthy', { metrics: { source: 'manual' } }),
    probe(2, 'failed', { metrics: { source: 'scheduled' } }), probe(3, 'degraded', { account_id: 'b' })] })
  const vm = view.setup(props, { expose() {}, emit() {} })
  const ids = () => vm.visible.value.map(row => row.record.id)
  vm.group.value = 'group'
  vm.query.value = 'EXAMPLE'
  assert.deepEqual(ids(), [1])
  assert.equal(vm.counts.value.find(item => item.state === 'healthy').count, 1)
  vm.source.value = 'scheduled'
  assert.deepEqual(ids(), [])
  vm.clearFilters()
  vm.group.value = 'ungrouped'
  assert.deepEqual(ids(), [3])
  vm.status.value = 'healthy'
  assert.deepEqual(ids(), [])
  props.page = 'errors'
  await nextTick()
  assert.deepEqual(ids(), [2])
})

const quota = { failure: { kind: 'quota_exhausted', http_status: 429, message: 'private' } }
const groupA = { id: 'a', name: '甲', enabled: true }
const groupB = { id: 'b', name: '乙', enabled: true }
const account = (id, groups = []) => ({ id, name: id, enabled: true, probe_supported: true, groups })

test('首页和最近报错保留分组下拉，同时提供当前目录的分组按钮', async () => {
  for (const page of ['home', 'errors']) {
    const html = await renderToString(createSSRApp(QualityView, viewProps({
      page, accounts: [account('a', [groupA]), account('b')], records: [probe(1, 'failed')],
    })))
    assert.match(html, /<select aria-label="账号分组"/)
    assert.match(html, /aria-pressed="true">全部</)
    assert.match(html, /aria-pressed="false">未分组</)
    assert.match(html, /aria-pressed="false">甲</)
  }
  const html = await renderToString(createSSRApp(imports['./GroupTags.vue'].default, {
    groups: [groupA], modelValue: 'a', ungrouped: false,
  }))
  assert.doesNotMatch(html, /未分组/)
  assert.match(html, /aria-pressed="true">甲</)
})

test('多模型先取最新再按账号计数，多组各计一次，选择单组后不展示其它组', async () => {
  const props = viewProps({ page: 'home', accounts: [account('a', [groupA, groupB]), account('b', [groupA]), account('c')],
    records: [probe(1, 'healthy'), probe(2, 'degraded', { model: 'Y' }), probe(3, 'degraded', { model: 'Z' }),
      probe(4, 'inconclusive', { metrics: quota, model: 'Q' }), probe(5, 'degraded', { account_id: 'b', mode: 'question' })] })
  const vm = view.setup(props, { expose() {}, emit() {} })
  const summary = () => vm.pageGroups.value.map(g => [g.name, g.total, g.degraded, g.quota, g.untested])
  assert.deepEqual(summary(), [['甲', 2, 1, 1, 1], ['乙', 1, 1, 1, 0], ['未分组', 1, 0, 0, 1]])
  assert.equal(vm.counts.value.find(item => item.state === 'degraded').count, 1)
  vm.group.value = 'a'
  assert.deepEqual(summary(), [['甲', 2, 1, 1, 1]])
  vm.status.value = 'untested'
  assert.deepEqual(summary(), [['甲', 1, 0, 0, 1]])
  assert.equal(vm.pageGroups.value[0].rows[0].id, 'b')
  vm.clearFilters()
  vm.query.value = 'Model-X'
  assert.deepEqual(summary(), [['甲', 1, 0, 0, 0], ['乙', 1, 0, 0, 0]])
  vm.clearFilters()
  vm.byGroup.value = false
  await nextTick()
  assert.deepEqual(summary(), [])
  assert.deepEqual(vm.pageRows.value.map(row => row.record?.id), [1, 2, 3, 4, undefined, undefined])
})

test('分组分页不截断组头统计，跨页成员不重复，筛选后重置页码', async () => {
  const accounts = Array.from({ length: 30 }, (_, id) => account(`member-${id}`, [groupA]))
  const vm = view.setup(viewProps({ page: 'home', accounts: [...accounts, account('other', [groupB])], records: [probe(1, 'degraded', { account_id: 'member-0' })] }), { expose() {}, emit() {} })
  assert.equal(vm.pageGroups.value[0].count, 3)
  assert.equal(vm.pageGroups.value[1].total, 1)
  const ids = []
  for (let page = 1; page <= vm.pageGroups.value[0].count; page++) {
    vm.memberPages.value.set(vm.pageGroups.value[0].id, page)
    const [bucket] = vm.pageGroups.value
    assert.equal(bucket.total, 30)
    assert.equal(bucket.degraded, 1)
    assert.equal(bucket.untested, 29)
    ids.push(...bucket.rows.map(member => member.id))
  }
  assert.deepEqual(ids, accounts.map(a => a.id))
  vm.query.value = 'member-2'
  await nextTick()
  assert.equal(vm.pageNumber.value, 1)
  assert.equal(vm.pageGroups.value[0].total, 11)
})

test('额度不足在首页和报错页独立筛选，不将普通 429 或重试成功计入', () => {
  const records = [probe(1, 'inconclusive', { metrics: quota }), probe(2, 'failed', { model: 'Y', metrics: quota }),
    probe(3, 'healthy', { model: 'Z', metrics: quota }), probe(4, 'inconclusive', { model: 'Q', metrics: { failure: { kind: 'rate_limited', http_status: 429 } } })]
  for (const page of ['home', 'errors']) {
    const vm = view.setup(viewProps({ page, accounts: [account('a')], records }), { expose() {}, emit() {} })
    vm.status.value = 'quota_exhausted'
    assert.deepEqual(vm.visible.value.map(row => row.result.label), ['额度不足', '额度不足'])
    assert.equal(vm.counts.value.find(item => item.state === 'quota_exhausted').count, page === 'home' ? 1 : 2)
    vm.status.value = 'inconclusive'
    assert.deepEqual(vm.visible.value.map(row => row.record.id), [4])
    if (page === 'errors') assert.deepEqual(vm.pageGroups.value, [])
  }
})


test('看板隐藏测试组 ALL，不丢失账号、改写目录或误伤相似组名', () => {
  const all = { id: 'test', name: 'ALL', enabled: true }
  const other = { id: 'other', name: 'ALL-2', enabled: true }
  const props = viewProps({ page: 'home', accounts: [account('a', [all, groupA]), account('b', [all]), account('c', [other])],
    records: [probe(1, 'degraded'), probe(2, 'inconclusive', { account_id: 'b', metrics: quota })] })
  const vm = view.setup(props, { expose() {}, emit() {} })
  assert.deepEqual(vm.pageGroups.value.map(item => [item.name, item.total]), [['甲', 1], ['未分组', 1], ['ALL-2', 1]])
  assert.equal(vm.counts.value[0].count, 3)
  assert.equal(vm.groups.value.some(group => group.name === 'ALL'), false)
  vm.group.value = 'ungrouped'
  assert.deepEqual(vm.visible.value.map(row => row.id), ['b'])
  assert.deepEqual(props.accounts[1].groups, [all])
})


test('隐藏同步移除跨组账号及其全部模型和报错，恢复后重新计数', async () => {
  const props = viewProps({ page: 'home', accounts: [account('a', [groupA, groupB]), account('b', [groupA])],
    records: [probe(1, 'failed'), probe(2, 'degraded', { model: 'Y' }), probe(3, 'inconclusive')] })
  const vm = view.setup(props, { expose() {}, emit() {} })
  const total = () => vm.counts.value[0].count
  const groups = () => vm.pageGroups.value.map(g => [g.name, g.total, g.untested])
  assert.equal(total(), 2)
  props.hiddenIds.add('a')
  assert.deepEqual(groups(), [['甲', 1, 1]])
  assert.equal(total(), 1)
  vm.byGroup.value = false
  assert.deepEqual(vm.pageRows.value.map(row => row.id), ['b'])
  props.page = 'errors'
  assert.equal(total(), 0)
  for (const page of ['home', 'errors']) {
    const html = await renderToString(createSSRApp(QualityView, { ...props, page, hiddenIds: new Set(['a', 'b']) }))
    assert.match(html, /<button(?![^>]*disabled)[^>]*>已隐藏 2<\/button>/)
    assert.doesNotMatch(html, /旧账号|清空历史|>隐藏</)
  }
  props.hiddenIds.delete('a')
  assert.deepEqual(vm.pageRows.value.map(row => row.record.id), [1, 3])
  assert.equal(total(), 2)
  props.page = 'home'
  assert.equal(total(), 3)
  vm.byGroup.value = true
  assert.deepEqual(groups(), [['甲', 2, 1], ['乙', 1, 0]])
})

test('历史账号显示名称和完整 ID 且只能清空，目录账号按全部历史决定能否清空', async () => {
  const id = 'removed-0123456789-abcdef'
  const render = fields => renderToString(createSSRApp(QualityView, viewProps(fields)))
  for (const page of ['home', 'errors']) {
    const html = await render({ page, accounts: [], records: [probe(1, 'failed', { account_id: id })] })
    assert.ok(html.includes(`旧账号 · ${id}`))
    assert.match(html, />清空历史</)
    assert.doesNotMatch(html, />隐藏</)
    const locked = await render({ page, accounts: [account('a')], records: [probe(1, 'failed')], actionsDisabled: true })
    assert.match(locked, /<button[^>]*disabled[^>]*>隐藏</)
    assert.match(locked, /<button[^>]*disabled[^>]*>清空历史</)
  }
  const fields = { page: 'home', accounts: [account('a')], records: [] }
  const empty = await render(fields)
  assert.match(empty, />隐藏</)
  assert.doesNotMatch(empty, />清空历史</)
  const question = await render({ ...fields, records: [probe(1, 'correct', { mode: 'question' })] })
  assert.match(question, />清空历史</)
})
