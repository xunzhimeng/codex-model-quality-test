<script setup lang="ts">
import type { Account } from './api'
defineProps<{ account?: Account; fallback: string }>()
</script>

<template>
  <span class="identity">
    <span class="identity-name">{{ account?.name || fallback }}</span>
    <span v-if="account?.email && account.email !== account.name" class="muted">{{ account.email }}</span>
    <span v-if="account?.groups.length" class="identity-groups">
      <span v-for="group in account.groups" :key="group.id" :class="{ inactive: !group.enabled }">{{ group.name }}{{ group.enabled ? '' : ' · 已停用' }}</span>
    </span>
    <span v-else-if="account" class="muted">未分组</span>
  </span>
</template>

<style scoped>
.identity { display: grid; grid-template-columns: minmax(0, 1fr); gap: 2px; min-width: 0; max-width: 100%; overflow-wrap: anywhere; text-align: left; line-height: 1.45; }
.identity-name { font-weight: 600; color: var(--text); }
.identity-groups { display: flex; flex-wrap: wrap; gap: 4px; margin-top: 2px; }
.identity-groups > span { background: var(--tint); color: var(--primary); border-radius: 5px; padding: 1px 6px; font-size: 12px; }
.identity-groups .inactive { background: var(--surface-alt); color: var(--muted); }
</style>
