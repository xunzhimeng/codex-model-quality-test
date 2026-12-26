import type { Account } from './api'
import { inGroup, matchesAccount } from './directory'

export const monitorLimit = 50

export interface AccountOption {
  id: string
  account?: Account
  reason: string
}

function isMonitorMode(mode: string) {
  return mode === 'monitor' || mode === 'monitor_question'
}

export function accountOptions(accounts: Account[], selected: ReadonlySet<string>, mode: string): AccountOption[] {
  const options: AccountOption[] = []
  const missing = new Set(selected)
  const monitor = isMonitorMode(mode)
  for (const account of accounts) {
    const { id, provider, authentication_kind } = account
    missing.delete(id)
    const isSiwc = provider === 'openai' && authentication_kind === 'siwc'
    const isOauth = provider === 'openai' && authentication_kind === 'oauth'
    const outsideMonitor = mode === 'monitor'
      ? !isOauth && !isSiwc
      : mode === 'monitor_question'
        ? !isOauth && !isSiwc
        : false
    if (outsideMonitor && !selected.has(id)) continue
    let reason = ''
    if (!account.enabled) reason = monitor ? '已停用，将跳过' : '已停用'
    else if (mode === 'probe' && isSiwc) reason = 'SIWC 走官方 Responses API，无 Codex 门票，仅支持题目测试'
    else if (mode === 'monitor' && isSiwc) reason = '门票探针仅支持 OAuth，请切换为问答巡检模式'
    else if (outsideMonitor || ((mode === 'probe' || mode === 'monitor') && !account.probe_supported)) reason = '不适用或令牌过期'
    options.push({ id, account, reason })
  }
  // 目录刷新不能静默丢掉任务中的账号，保留入口供用户取消
  return [...Array.from(missing, id => ({ id, reason: '已从宿主移除' })), ...options]
}

export function filterOptions(options: AccountOption[], query: string, group: string) {
  const search = query.trim().toLowerCase()
  return options.filter(({ id, account }) => inGroup(account, group) &&
    (account ? matchesAccount(account, search) : id.toLowerCase().includes(search)))
}

export function updateSelection(selected: ReadonlySet<string>, options: AccountOption[], add: boolean, mode: string): string[] {
  const next = new Set(selected)
  const monitor = isMonitorMode(mode)
  for (const { id, reason } of options) {
    if (!add) next.delete(id)
    else if (!reason) {
      if (monitor && next.size >= monitorLimit) break
      next.add(id)
    }
  }
  return [...next]
}
