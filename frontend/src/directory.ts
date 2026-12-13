import type { Account, AccountGroup } from './api'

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
  return [account.name, account.email, account.id, account.provider, ...account.groups.map(g => g.name)]
    .some(value => value?.toLowerCase().includes(search))
}
