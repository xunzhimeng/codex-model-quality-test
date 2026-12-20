import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import ts from 'typescript'

const require = createRequire(import.meta.url)
const vue = require('vue')
const { parse, compileScript } = require('vue/compiler-sfc')
const { renderToString } = require('vue/server-renderer')

function load(source, imports = {}, globals = {}) {
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', ...Object.keys(globals), code)(name => imports[name] || require(name), exports, ...Object.values(globals))
  return exports
}

let nextResponse
const requestCalls = []
const api = { request: async (path, body) => {
  requestCalls.push({ path, body })
  if (nextResponse instanceof Error) throw nextResponse
  return nextResponse
} }
const result = load(readFileSync(new URL('../src/result.ts', import.meta.url), 'utf8'))
const queue = load(readFileSync(new URL('../src/queue.ts', import.meta.url), 'utf8'))
const models = { useModels: () => ({ models: vue.ref([]), modelsLoading: vue.ref(false), modelsError: vue.ref(''), loadModels: async () => {} }) }
const { descriptor } = parse(readFileSync(new URL('../src/App.vue', import.meta.url), 'utf8'))
const App = load(compileScript(descriptor, { id: 'history-delete-test' }).content, {
  vue: { ...vue, onMounted: () => {} },
  './api': api,
  './queue': queue,
  './models': models,
  './result': result,
  './directory': load(readFileSync(new URL('../src/directory.ts', import.meta.url), 'utf8')),
  './AccountIdentity.vue': {}, './AccountPicker.vue': {}, './QualityView.vue': {},
  './MonitorPanel.vue': {}, './GroupTags.vue': {}, './dialog': { showDialog: () => {} },
  './ProbeDetails.vue': {},
}).default

const { descriptor: probeDescriptor } = parse(readFileSync(new URL('../src/ProbeDetails.vue', import.meta.url), 'utf8'))
const ProbeDetails = load(compileScript(probeDescriptor, { id: 'history-delete-probe-test', inlineTemplate: true }).content, {
  vue,
  './result': result,
}).default

global.document = { activeElement: null }

function record(accountId, accountName, id = `${accountId}-record`) {
  return {
    id, batch_id: 'batch', account_id: accountId, account_name: accountName, mode: 'probe', model: 'model', effort: 'default',
    question_id: null, question_title: null, prompt: null, expected: null, status: 'inconclusive', started_at_ms: 1,
    finished_at_ms: 2, latency_ms: 1, answer: null, detail: '未取得判定', metrics: {},
  }
}

function appWithHistory() {
  const app = App.setup({}, { expose: () => {} })
  app.tab.value = 'history'
  app.catalog.value = { accounts: [{ id: 'catalog-account', name: '目录名称', groups: [] }], keys: [], questions: [], bank_version: null, version: '' }
  app.records.value = [record('catalog-account', '历史名称'), record('deleted-account', '已删除账号', 'old-1'), record('deleted-account', '旧名称', 'old-2')]
  app.historyVersion.value = 7
  return app
}

test('按账号 ID 区分同名历史和已移除账号，不受列表搜索筛选影响', () => {
  const app = appWithHistory()
  app.records.value.push(record('different-id', '目录名称'))
  app.search.value = 'old'
  assert.deepEqual([...app.historyAccounts.value.values()], [
    { id: 'catalog-account', name: '目录名称', count: 1 },
    { id: 'deleted-account', name: '已删除账号', count: 2 },
    { id: 'different-id', name: '目录名称', count: 1 },
  ])
  app.openHistoryDelete('different-id')
  assert.equal(app.historyDeleteTarget.value.id, 'different-id')
})

test('清除历史使用打开时的账号、版本和数量快照，成功更新历史并关闭相同账号详情', async () => {
  const app = appWithHistory()
  requestCalls.length = 0
  const current = app.records.value[1]
  app.current.value = current
  app.openHistoryDelete('deleted-account')
  assert.equal(app.historyDeleteTarget.value.version, 7)
  assert.equal(app.historyDeleteTarget.value.count, 2)
  // 弹窗打开后变化的列表不能改变已经确认的删除目标和名称
  app.records.value[1].account_name = '变更后的别称'
  app.openHistoryDelete('catalog-account')
  assert.equal(app.historyDeleteTarget.value.name, '已删除账号')

  let payload
  nextResponse = { deleted: 2, history: { records: [app.records.value[0]], evicted: 3, version: 8 } }
  await app.deleteHistory()
  payload = requestCalls[0]
  assert.deepEqual(payload, { path: 'history/delete', body: { account_id: 'deleted-account', expected_version: 7 } })
  assert.equal(app.records.value.length, 1)
  assert.equal(app.evicted.value, 3)
  assert.equal(app.historyVersion.value, 8)
  assert.equal(app.current.value, null)
  assert.equal(app.historyDeleteTarget.value, null)
  assert.equal(app.notice.value, '已清除 2 条历史记录')
})

test('历史CAS冲突刷新后必须重新确认，不会静默重试删除', async () => {
  const app = appWithHistory()
  requestCalls.length = 0
  app.openHistoryDelete('deleted-account')
  const conflict = new Error('测试记录已变化，请刷新并重新确认清除')
  conflict.status = 409
  nextResponse = conflict
  // 冲突后的刷新请求返回新版本；只调用一次删除请求，第二次调用前按钮保持不可用。
  let calls = 0
  api.request = async (path, body) => {
    requestCalls.push({ path, body })
    calls++
    if (path === 'history/delete') throw conflict
    return { records: [record('deleted-account', '已删除账号')], evicted: 0, version: 9 }
  }
  await app.deleteHistory()
  assert.equal(calls, 2)
  assert.equal(app.historyVersion.value, 9)
  assert.equal(app.historyDeleteStale.value, true)
  assert.match(app.historyDeleteError.value, /请关闭后重新确认/)

  assert.equal(app.historyDeleteTarget.value.id, 'deleted-account')
  await app.deleteHistory()
  assert.equal(calls, 2)
})

test('显式transport才展示网络路径，旧探针记录未提供时不猜测', async () => {
  const direct = await renderToString(vue.createSSRApp({ render: () => vue.h(ProbeDetails, { metrics: { transport: 'direct' } }) }))
  const proxy = await renderToString(vue.createSSRApp({ render: () => vue.h(ProbeDetails, { metrics: { transport: 'account_proxy' } }) }))
  const legacy = await renderToString(vue.createSSRApp({ render: () => vue.h(ProbeDetails, { metrics: {} }) }))
  assert.match(direct, /网络路径：服务器直连/)
  assert.match(proxy, /网络路径：账号代理/)
  const host = await renderToString(vue.createSSRApp({ render: () => vue.h(ProbeDetails, { metrics: { transport: 'host_account' } }) }))
  assert.match(host, /网络路径：宿主指定账号 · 不绑定客户端 Key/)
  const hostWithKey = await renderToString(vue.createSSRApp({ render: () => vue.h(ProbeDetails, { metrics: { transport: 'host_account', client_key_id: 'key-1' } }) }))
  assert.match(hostWithKey, /网络路径：宿主指定账号 · Key仅限定范围，不计入账单/)
  assert.doesNotMatch(host, /免费|账单|不计费/)
  assert.doesNotMatch(legacy, /网络路径：/)
})


test('隐藏只同步名单，恢复失败时保留原名单，测试记录始终可见', async () => {
  const app = appWithHistory()
  requestCalls.length = 0
  api.request = async (path, body) => {
    requestCalls.push({ path, body })
    if (body && !body.hidden) throw new Error('隐藏名单保存未确认，请刷新后核对')
    return { ids: ['catalog-account'] }
  }
  await app.changeVisibility('catalog-account', true)
  assert.deepEqual(requestCalls[0], { path: 'hidden-accounts', body: { account_id: 'catalog-account', hidden: true } })
  assert.equal(app.displayedRecords.value.length, 3)
  assert.equal(app.historyVersion.value, 7)
  await app.changeVisibility('catalog-account', false)
  assert.deepEqual([...app.hiddenIds.value], ['catalog-account'])
  assert.match(app.hiddenError.value, /保存未确认/)
  assert.equal(app.changingId.value, '')
})

test('首次读取失败不使用空名单，后续刷新失败保留已确认名单', async () => {
  const app = appWithHistory()
  api.request = async () => { throw new Error('读取失败') }
  await app.refreshHidden()
  assert.equal(app.hiddenIds.value, undefined)
  api.request = async () => ({ ids: ['catalog-account'] })
  await app.refreshHidden()
  assert.equal(app.hiddenError.value, '')
  api.request = async () => { throw new Error('读取失败') }
  await app.refreshHidden()
  assert.deepEqual([...app.hiddenIds.value], ['catalog-account'])
})
