import type { Account, TestRecord } from './api'
import { groupMembers } from './directory'
import { isQuotaFailure, resultView, type ProbeMetrics } from './result'

export type QualityPage = 'home' | 'errors'
export const sources = { manual: '手动', scheduled: '定时', unknown: '来源未记录' }
const errors = ['failed', 'inconclusive']
const errorStates = ['quota_exhausted', ...errors]
const probeStates = ['degraded', 'healthy', ...errorStates, 'untested']

export function qualityStates(page: QualityPage) {
  return page === 'home' ? probeStates : errorStates
}

export function stateLabel(state: string) {
  return state === 'untested' ? '未测' : resultView({ status: state }).label
}

function sourceOf(record: TestRecord) {
  const source = record.metrics?.source
  return source === 'manual' || source === 'scheduled' ? source : 'unknown'
}

// 只传递最终失败分类，不把上游消息、历史尝试或自由文本带到列表
export function qualityResult(record: TestRecord) {
  const state = isQuotaFailure(record) ? 'quota_exhausted' : record.status
  const base = resultView({ status: state })
  if (!errors.includes(state)) return { state, ...base }
  const failure = (record.metrics as ProbeMetrics)?.failure
  if (failure) {
    const metrics = { failure: { ...failure, message: base.label } }
    return { state, ...resultView({ status: state, metrics }) }
  }
  // 题目和旧探针的 HTTP 状态可能只存在于安全摘要中
  const label = resultView(record).label
  const safe = /^(?:HTTP [3-5]\d\d · )?(?:请求超时|连接失败|响应读取失败)$/.test(label)
  const http = label.match(/^HTTP [3-5]\d\d\b/)?.[0]
  return { state, ...base, label: safe ? label : http || base.label }
}

function makeRow(record: TestRecord, account?: Account) {
  const source = sourceOf(record)
  const mode = record.mode === 'question' ? '题目测试' : '探针'
  const metrics = record.metrics as ProbeMetrics
  const trigger = source !== 'scheduled' ? '' : metrics.monitor?.confirmation ? ' · 确认复测'
    : metrics.quota_recheck ? ' · 额度复测' : metrics.idle_wakeup ? ' · 空闲唤醒' : ''
  return {
    id: record.account_id, account, record, source,
    sourceLabel: `${mode} · ${sources[source]}${trigger}`,
    result: qualityResult(record), trail: [] as TestRecord[],
  }
}

type QualityRow = ReturnType<typeof makeRow> | {
  id: string; account: Account; record: null; source: ''; sourceLabel: ''; result: { state: 'untested'; label: string }; trail: []
}

export function qualityRows(page: QualityPage, records: TestRecord[], accounts: Account[] = []): QualityRow[] {
  const byId = new Map(accounts.map(account => [account.id, account]))
  if (page === 'errors') return records.filter(record => errors.includes(record.status))
    .map(record => makeRow(record, byId.get(record.account_id)))

  // 先取完整历史的最近探针，筛选后不能让旧故障重新出现，也不能把已测账号算成未测
  const latest = new Map<string, ReturnType<typeof makeRow>>()
  const untested = new Map(byId)
  for (const record of records) {
    if (record.mode !== 'probe') continue
    untested.delete(record.account_id)
    const key = JSON.stringify([record.account_id, record.model])
    if (!latest.has(key)) latest.set(key, makeRow(record, byId.get(record.account_id)))
    const row = latest.get(key)!
    if (row.trail.length < 8) row.trail.unshift(record)
  }
  const rows: QualityRow[] = [...latest.values()]
  for (const [id, account] of untested) {
    rows.push({ id, account, record: null, source: '', sourceLabel: '', result: { state: 'untested', label: stateLabel('untested') }, trail: [] })
  }
  return rows
}

export function matchesQuality(row: QualityRow, query: string) {
  const { record, result, sourceLabel } = row
  const term = query.trim().toLowerCase()
  return [record?.account_name, row.id, record?.model, result.label, stateLabel(result.state), sourceLabel]
    .some(value => value?.toLowerCase().includes(term))
}

export function qualityGroups(rows: QualityRow[], groupId: string) {
  const members = new Map<string, { id: string; account?: Account; degraded: boolean; quota: boolean; probes: ReturnType<typeof makeRow>[] }>()
  for (const row of rows) {
    const { id, account } = row
    if (!members.has(id)) members.set(id, { id, account, degraded: false, quota: false, probes: [] })
    const member = members.get(id)!
    member.degraded ||= row.result.state === 'degraded'
    member.quota ||= row.result.state === 'quota_exhausted'
    if (row.record) member.probes.push(row)
  }
  // 已按成员资格过滤，限制多组账号的展示范围，同时保留停用的 CPR 分组
  const scoped = [...members.values()].map(member => {
    const account = member.account
    if (!account || !groupId || groupId === 'ungrouped') return member
    return { ...member, account: { ...account, groups: account.groups.filter(group => group.id === groupId) } }
  })
  return groupMembers(scoped).map(group => ({ ...group, total: group.rows.length,
    untested: group.rows.filter(member => !member.probes.length).length }))
}
