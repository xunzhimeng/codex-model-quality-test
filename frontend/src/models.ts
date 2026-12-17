import { ref, type Ref } from 'vue'
import { request, type Key } from './api'

const defaultModel = 'gpt-6.1-terra'
export const internalChannel = '系统内部通道（不绑定 Key）'

export function defaultKey(keys: Key[]) {
  return keys.find(key => key.enabled && key.name === '全部测试')?.id ?? null
}

// 只有显式的 null 表示内部通道；目录里找不到或已停用的 Key 不能降为内部调用
export function availableKey(keys: Key[], id: string | null | undefined) {
  if (id === null) return null
  return id && keys.some(key => key.enabled && key.id === id) ? id : undefined
}

export function chooseModel(models: string[], current: string) {
  if (models.includes(current)) return current
  return models.includes(defaultModel) ? defaultModel : models[0] || ''
}

export function useModels(key: () => string | null | undefined, model: Ref<string>) {
  const models = ref<string[]>([]), modelsLoading = ref(false), modelsError = ref('')
  let version = 0
  let lastKey: string | null | undefined
  let pending: Promise<void> | undefined
  // 同一页面只复用当前 Key 的成功目录，手动刷新和切换 Key 时重新查询
  function loadModels(refresh = false) {
    const keyId = key()
    if (!refresh && keyId && keyId === lastKey && (modelsLoading.value || models.value.length)) {
      if (modelsLoading.value) return pending
      model.value = chooseModel(models.value, model.value)
      return
    }
    lastKey = keyId
    pending = fetchModels(keyId, ++version)
    return pending
  }
  async function fetchModels(keyId: string | null | undefined, current: number) {
    models.value = []; modelsError.value = ''; modelsLoading.value = false
    if (keyId === null && !model.value) model.value = defaultModel
    if (!keyId) return
    modelsLoading.value = true
    try {
      const result = await request<{ models: string[] }>('models', { client_key_id: keyId })
      // Key切换后迟到的响应不能覆盖当前目录和默认值
      if (current !== version) return
      models.value = result.models
      model.value = chooseModel(result.models, model.value)
    } catch (e) {
      if (current === version) modelsError.value = (e as Error).message
    } finally { if (current === version) modelsLoading.value = false }
  }
  return { models, modelsLoading, modelsError, loadModels }
}
