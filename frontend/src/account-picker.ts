import type { Account } from './api'
import { inGroup, matchesAccount } from './directory'

export const monitorLimit = 50

export interface AccountOption {
  id: string
  account?: Account
  reason: string
}

export function accountOptions(accounts: Account[], selected: ReadonlySet<string>, mode: string): AccountOption[] {
  const options: AccountOption[] = []
  const missing = new Set(selected)
  for (const account of accounts) {
    const { id, provider, authentication_kind } = account
    missing.delete(id)
    const outsideMonitor = mode === 'monitor' && (provider !== 'openai' || authentication_kind !== 'oauth')
    if (outsideMonitor && !selected.has(id)) continue
    let reason = ''
    if (!account.enabled) reason = mode === 'monitor' ? '已停用，将跳过' : '已停用'
    else if (outsideMonitor || (mode !== 'question' && !account.probe_supported)) reason = '不适用或令牌过期'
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
  for (const { id, reason } of options) {
    if (!add) next.delete(id)
    else if (!reason) {
      if (mode === 'monitor' && next.size >= monitorLimit) break
      next.add(id)
    }
  }
  return [...next]
}
