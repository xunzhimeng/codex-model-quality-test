import type { TestRecord } from './api'
import { resultView, type ProbeMetrics } from './result'

export type QualityPage = 'home' | 'errors'
export const sources = { manual: '手动', scheduled: '定时', unknown: '来源未记录' }
const errorStates = ['failed', 'inconclusive']
const probeStates = ['degraded', 'healthy', ...errorStates]

export function qualityStates(page: QualityPage) {
  return page === 'home' ? probeStates : errorStates
}

function sourceOf(record: TestRecord) {
  const source = record.metrics?.source
  return source === 'manual' || source === 'scheduled' ? source : 'unknown'
}

// 列表只展示结构化分类和 HTTP 状态，不把自由文本或历史尝试当作最终失败原因
function failureReason(record: TestRecord) {
  if (!errorStates.includes(record.status)) return ''
  const failure = (record.metrics as ProbeMetrics)?.failure
  if (!failure) {
    // 题目和旧探针的 HTTP 状态可能只存在于安全摘要中
    const label = resultView(record).label
    return label.match(/^HTTP [3-5]\d\d\b/)?.[0] || ''
  }
  const metrics = { failure: { ...failure, message: '未分类' } }
  return resultView({ status: record.status, metrics }).label
}

function makeRow(record: TestRecord) {
  const source = sourceOf(record)
  const mode = record.mode === 'question' ? '题目测试' : '探针'
  const confirmation = source === 'scheduled' && (record.metrics as ProbeMetrics).monitor?.confirmation
  return {
    record, source, sourceLabel: `${mode} · ${sources[source]}${confirmation ? ' · 确认复测' : ''}`,
    result: resultView({ status: record.status }), reason: failureReason(record), trail: [] as TestRecord[],
  }
}

export function qualityRows(page: QualityPage, records: TestRecord[]) {
  if (page === 'errors') return records.filter(record => errorStates.includes(record.status)).map(makeRow)

  // 先按完整历史确定最新探针，再筛选，避免较早的故障替代已恢复的结果
  const latest = new Map<string, ReturnType<typeof makeRow>>()
  for (const record of records) {
    if (record.mode !== 'probe') continue
    const key = JSON.stringify([record.account_id, record.model])
    if (!latest.has(key)) latest.set(key, makeRow(record))
    const row = latest.get(key)!
    if (row.trail.length < 8) row.trail.unshift(record)
  }
  return [...latest.values()]
}

export function matchesQuality(row: ReturnType<typeof makeRow>, query: string) {
  const { record, result, reason, sourceLabel } = row
  return [record.account_name, record.account_id, record.model, result.label, reason, sourceLabel]
    .some(value => value.toLowerCase().includes(query.trim().toLowerCase()))
}
