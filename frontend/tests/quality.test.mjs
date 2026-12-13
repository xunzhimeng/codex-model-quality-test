import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import test from 'node:test'
import ts from 'typescript'
import { reactive, nextTick } from 'vue'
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
const quality = load(read('quality.ts'), { './result': result })
const { descriptor } = parse(read('QualityView.vue'))
const view = load(compileScript(descriptor, { id: 'quality' }).content, {
  './result': result, './quality': quality, './directory': load(read('directory.ts')), './AccountIdentity.vue': {},
}).default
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
  assert.equal(rows[0].result.label, '未取得判定')
  assert.equal(rows[0].reason, 'HTTP 429 · 上游限流')
  assert.equal(rows[1].source, 'unknown')
  assert.equal(rows[1].result.label, '调用失败')
  const [legacy] = quality.qualityRows('errors', [probe('legacy', 'failed', { mode: 'question', detail: '模型调用失败，HTTP 403，安全摘要' })])
  assert.equal(legacy.reason, 'HTTP 403')
  assert.equal(quality.matchesQuality(legacy, '403'), true)
  assert.equal(quality.qualityRows('home', records)[0].reason, '')
})

test('搜索和原因摘要不含自由文本、回答、Key 或原始指标', () => {
  const secret = 'private-value'
  const [row] = quality.qualityRows('errors', [probe(1, 'failed', {
    detail: secret, answer: secret, metrics: { client_key_id: secret, failure: { kind: 'unknown', message: secret } },
  })])
  assert.equal(quality.matchesQuality(row, secret), false)
  assert.equal(quality.matchesQuality(row, '  MODEL-x '), true)
  assert.equal(quality.matchesQuality(row, '旧账号'), true)
  assert.ok(!row.reason.includes(secret))
})

test('筛选与计数使用同一批最新结果，切换至报错页恢复全部保留记录', async () => {
  const props = reactive({ page: 'home', accounts: [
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
