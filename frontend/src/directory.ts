import type { Account, AccountGroup } from './api'

export function authKindBadge(kind?: string | null): { label: string; className: string } | null {
  if (kind === 'siwc') return { label: 'SIWC', className: 'auth-siwc' }
  if (kind === 'oauth') return { label: 'OAuth', className: 'auth-oauth' }
  if (kind === 'api_key') return { label: 'API Key', className: 'auth-key' }
  return kind ? { label: kind, className: 'auth-other' } : null
}

// ALL 是测试用的汇总组，只在看板隐藏，不能从任务配置或测试选择器移除
export function isDashboardGroup(group: AccountGroup) {
  return group.name !== 'ALL'
}

export function dashboardAccount(account: Account): Account {
  if (account.groups.every(isDashboardGroup)) return account
  return { ...account, groups: account.groups.filter(isDashboardGroup) }
}

export function groupsFor(accounts: Account[]): AccountGroup[] {
  const groups = new Map<string, AccountGroup>()
  for (const account of accounts) {
    for (const group of account.groups) groups.set(group.id, group)
  }
  return Array.from(groups.values()).sort((a, b) => a.name.localeCompare(b.name, 'zh-CN'))
}

export function inGroup(account: Account | undefined, groupId: string) {
  if (!groupId) return true
  if (!account) return false
  return groupId === 'ungrouped' ? !account.groups.length : account.groups.some(g => g.id === groupId)
}

export function matchesAccount(account: Account | undefined, query: string) {
  const search = query.trim().toLowerCase()
  if (!search) return true
  if (!account) return false
  return [account.name, account.email, account.id, account.provider, account.authentication_kind, ...account.groups.map(g => g.name)]
    .some(value => value?.toLowerCase().includes(search))
}

export const otherMembers = '其他账号'

export interface GroupMember { id: string; account?: Account; degraded: boolean; quota: boolean }

// 按账号 ID 计数而不是按探针次数。多组成员在每个所属组各计一次
export function groupMembers<T extends GroupMember>(members: T[], selectedIds?: string[]) {
  const buckets = new Map<string, { id: string; name: string; rows: T[]; degraded: number; quota: number }>()
  const selected = selectedIds?.length ? new Set(selectedIds) : null
  const seen = new Set<string>()
  for (const member of members) {
    if (seen.has(member.id)) continue
    seen.add(member.id)
    const groups = member.account?.groups || []
    const matched = selected ? groups.filter(g => g.enabled && selected.has(g.id)) : groups
    const targets = matched.filter(isDashboardGroup)
    // 动态任务可能显式选了 ALL，只命中该组的成员仍需能查看状态和暂停
    const fallback = !member.account ? '已移除账号' : !selected ? '未分组' : matched.length ? otherMembers : '待同步'
    for (const group of targets.length ? targets : [{ id: '', name: fallback, enabled: true }]) {
      const key = group.id ? `group:${group.id}` : fallback
      let bucket = buckets.get(key)
      if (!bucket) {
        bucket = { id: key, name: group.name + (group.enabled === false ? '（已停用）' : ''), rows: [], degraded: 0, quota: 0 }
        buckets.set(key, bucket)
      }
      bucket.rows.push(member)
      if (member.degraded) bucket.degraded++
      if (member.quota) bucket.quota++
    }
  }
  return [...buckets.values()].sort((a, b) => b.degraded - a.degraded || b.quota - a.quota || a.name.localeCompare(b.name, 'zh-CN'))
}
