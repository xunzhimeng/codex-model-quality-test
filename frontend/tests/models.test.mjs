import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import ts from 'typescript'
const require = createRequire(import.meta.url)
let requestModels
function load(file, imports = {}) {
  let source = readFileSync(new URL(`../src/${file}`, import.meta.url), 'utf8')
  if (file.endsWith('.vue')) {
    const { parse, compileScript } = require('vue/compiler-sfc')
    source = compileScript(parse(source).descriptor, { id: file }).content
  }
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', code)(name => imports[name] || (name.endsWith('.vue') ? {} : require(name)), exports)
  return exports
}
const api = { request: (...args) => requestModels(...args) }
const models = load('models.ts', { './api': api })
const { chooseModel, defaultKey, useModels } = models
const { ref } = require('vue')
test('默认模型只从当前Key可见目录选择并保留有效选择', () => {
  assert.equal(chooseModel(['other', 'gpt-6.1-terra'], ''), 'gpt-6.1-terra')
  assert.equal(chooseModel(['other', 'gpt-6.1-terra'], 'other'), 'other')
  assert.equal(chooseModel(['only'], 'removed'), 'only')
  assert.equal(chooseModel([], 'removed'), '')
})
test('切换Key丢弃迟到响应，内部通道保留实际模型并清空目录', async () => {
  const replies = new Map()
  requestModels = (path, body) => new Promise(resolve => replies.set(body.client_key_id, resolve))
  let key = 'first'; const model = ref(''), state = useModels(() => key, model)
  const first = state.loadModels(); key = 'second'; const second = state.loadModels()
  replies.get('second')({ models: ['second-model'] }); await second
  replies.get('first')({ models: ['first-model'] }); await first
  assert.deepEqual(state.models.value, ['second-model']); assert.equal(model.value, 'second-model')
  key = null; await state.loadModels()
  assert.equal(model.value, 'second-model'); assert.equal(state.modelsLoading.value, false)
  assert.deepEqual(state.models.value, [])
})
test('模型加载失败可重试，空目录不伪造默认模型', async () => {
  requestModels = async () => { throw new Error('fixture-error') }
  const model = ref('old'), state = useModels(() => 'key', model)
  await state.loadModels(); assert.equal(state.modelsError.value, 'fixture-error'); assert.equal(model.value, 'old')
  requestModels = async () => ({ models: [] })
  await state.loadModels(); assert.equal(state.modelsError.value, ''); assert.equal(model.value, '')
  requestModels = async () => ({ models: ['available'] })
  await state.loadModels(); assert.equal(model.value, 'available')
})

test('过期失败与finally不会清除新Key的加载状态', async () => {
  const replies = new Map()
  requestModels = (path, body) => new Promise((resolve, reject) => replies.set(body.client_key_id, { resolve, reject }))
  let key = 'first'; const model = ref('old'), state = useModels(() => key, model)
  const first = state.loadModels(); key = 'second'; const second = state.loadModels()
  replies.get('first').reject(new Error('stale-error')); await first
  assert.equal(state.modelsError.value, ''); assert.equal(state.modelsLoading.value, true)
  assert.equal(model.value, 'old')
  replies.get('second').resolve({ models: ['second-model'] }); await second
  assert.equal(state.modelsLoading.value, false); assert.equal(model.value, 'second-model')
})


test('默认 Key 只匹配启用的「全部测试」，不按名称前缀误选', () => {
  const keys = [{ id: 'disabled', name: '全部测试', enabled: false }, { id: 'other', name: '全部测试2', enabled: true }]
  assert.equal(defaultKey(keys), null)
  assert.equal(defaultKey([...keys, { id: 'target', name: '全部测试', enabled: true }]), 'target')
})

test('同一 Key 合并在途请求，复用成功目录，主动刷新重新读取', async () => {
  let calls = 0
  requestModels = async () => ({ models: [String(++calls), 'gpt-6.1-terra'] })
  const model = ref(''), state = useModels(() => 'key', model)
  await Promise.all([state.loadModels(), state.loadModels()])
  assert.equal(model.value, 'gpt-6.1-terra')
  model.value = '1'
  await state.loadModels()
  assert.equal(calls, 1)
  assert.equal(model.value, '1')
  await state.loadModels(true)
  assert.equal(calls, 2)
  assert.equal(model.value, 'gpt-6.1-terra')
})


const App = load('App.vue', {
  vue: { ...require('vue'), onMounted: () => {} }, './models': models, './api': api,
  './result': load('result.ts'), './queue': load('queue.ts'), './directory': load('directory.ts'), './dialog': {},
}).default
const all = { id: 'all', name: '全部测试', enabled: true }
async function manual(keys) {
  const calls = []
  requestModels = async (path, body) => {
    calls.push([path, body])
    if (path === 'catalog') return { keys, accounts: [{ id: 'a', enabled: true, probe_supported: true, groups: [] }], questions: [{ id: 'q' }], version: 'v1' }
    if (path === 'history') return { records: [] }
    if (path === 'hidden-accounts') return { ids: [] }
    if (path === 'models') return { models: ['visible'] }
    if (path === 'run') return { record: { id: 'record', status: 'healthy' } }
  }
  const app = App.setup({}, { expose() {} })
  await app.reload()
  app.navigate('new')
  app.selectedAccounts.value = ['a']
  return { app, calls }
}

test('手动内部探针允许实际模型，题目必须切换到启用的 Key', async () => {
  const { app, calls } = await manual([{ ...all, name: '其他' }])
  assert.equal(app.key.value, null)
  assert.equal(app.model.value, 'gpt-6.1-terra')
  app.model.value = '  '
  assert.equal(app.validModel.value, false)
  app.model.value = 'real-model'
  await app.run()
  assert.equal(calls.some(([path]) => path === 'models'), false)
  const body = calls.find(([path]) => path === 'run')[1]
  assert.equal(body.client_key_id, null)
  assert.equal(body.model, 'real-model')
  app.changeMode('question')
  assert.equal(app.validModel.value, false)
  await app.run()
  assert.equal(calls.filter(([path]) => path === 'run').length, 1)
  app.key.value = 'all'
  await app.loadModels()
  assert.equal(app.validModel.value, true)
  await app.run()
  assert.equal(calls.filter(([path]) => path === 'run').at(-1)[1].client_key_id, 'all')
})

test('刷新及切换模式不替换失效 Key，明确选择内部后刷新和复测保留模型', async () => {
  const keys = [all]
  const { app } = await manual(keys)
  assert.equal(app.key.value, 'all')
  for (const replacement of [[{ ...all, enabled: false }], []]) {
    keys.splice(0, keys.length, ...replacement)
    await app.reload()
    app.changeMode('question')
    app.changeMode('probe')
    assert.equal(app.key.value, 'all')
    assert.equal(app.validModel.value, false)
  }
  app.key.value = null
  app.changeKey()
  keys.push(all)
  app.model.value = 'custom'
  await app.reload()
  assert.equal(app.key.value, null)
  assert.equal(app.model.value, 'custom')
  app.navigate('home')
  app.prepareProbe('a', 'original')
  await app.loadModels(true)
  assert.equal(app.model.value, 'original')
  assert.equal(app.validModel.value, true)
})

test('手动测试中选中 SIWC 账号时仅允许题目测试，取消 SIWC 后可切回探针', async () => {
  requestModels = async (path) => {
    if (path === 'catalog') return {
      keys: [all],
      accounts: [
        { id: 'oauth-1', name: 'OAuth号', provider: 'openai', authentication_kind: 'oauth', enabled: true, probe_supported: true, question_supported: true, groups: [] },
        { id: 'siwc-1', name: 'SIWC号', provider: 'openai', authentication_kind: 'siwc', enabled: true, probe_supported: false, question_supported: true, groups: [] },
      ],
      questions: [{ id: 'candy', title: '糖果' }],
      version: 'v1',
    }
    if (path === 'history') return { records: [] }
    if (path === 'hidden-accounts') return { ids: [] }
    if (path === 'models') return { models: ['gpt-5.4'] }
    if (path === 'run') return { record: { id: 'r1', status: 'correct' } }
  }
  const app = App.setup({}, { expose() {} })
  await app.reload()
  app.navigate('new')
  assert.equal(app.hasSiwcAccounts.value, true)
  app.changeMode('question')
  app.selectedAccounts.value = ['oauth-1', 'siwc-1']
  assert.equal(app.selectedHasSiwc.value, true)
  assert.deepEqual(app.selectedSiwcIds.value, ['siwc-1'])
  app.switchToProbeWithoutSiwc()
  assert.equal(app.mode.value, 'probe')
  assert.deepEqual(app.selectedAccounts.value, ['oauth-1'])
  assert.equal(app.selectedHasSiwc.value, false)
})
