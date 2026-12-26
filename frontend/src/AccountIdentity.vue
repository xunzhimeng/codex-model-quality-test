<script setup lang="ts">
import { computed } from 'vue'
import type { Account } from './api'
const props = defineProps<{ account?: Account; fallback: string }>()
const authBadge = computed(() => {
  const kind = props.account?.authentication_kind
  if (kind === 'siwc') return { label: 'SIWC', className: 'auth-siwc' }
  if (kind === 'oauth') return { label: 'OAuth', className: 'auth-oauth' }
  if (kind === 'api_key') return { label: 'API Key', className: 'auth-key' }
  return kind ? { label: kind, className: 'auth-other' } : null
})
</script>

<template>
  <span class="identity">
    <span class="identity-head">
      <span class="identity-name">{{ account?.name || fallback }}</span>
      <span v-if="authBadge" class="auth-badge" :class="authBadge.className">{{ authBadge.label }}</span>
    </span>
    <span v-if="account?.email && account.email !== account.name" class="muted">{{ account.email }}</span>
    <span v-if="account?.groups.length" class="identity-groups">
      <span v-for="group in account.groups" :key="group.id" :class="{ inactive: !group.enabled }">{{ group.name }}{{ group.enabled ? '' : ' · 已停用' }}</span>
    </span>
    <span v-else-if="account" class="muted">未分组</span>
  </span>
</template>

<style scoped>
.identity {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 2px;
  min-width: 0;
  max-width: 100%;
  overflow-wrap: anywhere;
  text-align: left;
  line-height: 1.4;
}
.identity-head {
  display: inline-flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 5px;
  min-width: 0;
}
.identity-name {
  font-size: 13px;
  font-weight: 600;
  color: var(--text);
  line-height: 1.38;
}
.auth-badge {
  display: inline-flex;
  align-items: center;
  flex: none;
  padding: 0 6px;
  min-height: 18px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 650;
  letter-spacing: 0.02em;
  line-height: 1.4;
}
.auth-badge.auth-oauth {
  background: var(--tint);
  color: var(--primary);
}
.auth-badge.auth-siwc {
  background: var(--siwc-bg);
  color: var(--siwc-fg);
}
.auth-badge.auth-key,
.auth-badge.auth-other {
  background: var(--neutral-bg);
  color: var(--text-secondary);
}
.identity > .muted {
  font-size: 12px;
  line-height: 1.35;
}
.identity-groups {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
  margin-top: 3px;
}
.identity-groups > span {
  display: inline-flex;
  align-items: center;
  max-width: 100%;
  background: var(--tint);
  color: var(--primary);
  border-radius: 5px;
  padding: 1px 6px;
  font-size: 11.5px;
  font-weight: 500;
  line-height: 1.45;
  overflow-wrap: anywhere;
}
.identity-groups .inactive {
  background: var(--neutral-bg);
  color: var(--muted);
}
</style>
