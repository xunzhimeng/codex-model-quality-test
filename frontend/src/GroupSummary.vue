<script setup lang="ts">
defineProps<{ name: string; total: number; degraded: number; quota: number; untested?: number }>()
</script>

<template>
  <summary class="group-summary">
    <span class="group-name">{{ name }}</span>
    <span class="group-total">{{ total }} 个账号</span>
    <span class="metrics">
      <span :class="{ degraded: degraded > 0 }">疑似降级 <b>{{ degraded }}</b></span>
      <span :class="{ quota: quota > 0 }">额度不足 <b>{{ quota }}</b></span>
      <span v-if="untested !== undefined">未测 <b>{{ untested }}</b></span>
    </span>
  </summary>
</template>

<style scoped>
.group-summary {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto auto;
  gap: 10px;
  width: 100%;
  min-height: 84px;
  padding: 12px 14px;
  background: var(--surface-subtle);
  border-radius: 10px;
  color: var(--muted);
  font-weight: 500;
  font-variant-numeric: tabular-nums;
  transition: background-color 150ms ease;
}
.group-summary::before { grid-area: 1 / 3; margin-right: 3px; }
.group-name { grid-area: 1 / 1; font-size: 14px; font-weight: 650; color: var(--text); overflow-wrap: anywhere; }
.group-total { grid-area: 1 / 2; font-size: 12px; white-space: nowrap; }
.metrics { grid-column: 1 / -1; display: flex; flex-wrap: wrap; gap: 6px 16px; font-size: 12px; }
.metrics span { display: inline-flex; align-items: baseline; gap: 5px; white-space: nowrap; }
.metrics b { font-size: 15px; font-weight: 650; color: var(--text-secondary); }
.metrics .degraded, .metrics .degraded b { color: var(--warning); }
.metrics .quota, .metrics .quota b { color: var(--danger); }
.monitor-task .group-summary { background: var(--surface); }
.group-summary:hover { background: var(--surface-hover); }
details[open] > .group-summary { background: var(--tint); color: var(--primary); }
details[open] > .group-summary:hover { background: var(--tint-strong); }
@media (min-width: 700px) {
  details[open] > .group-summary { display: flex; flex-wrap: wrap; gap: 8px 18px; min-height: 44px; padding-block: 9px; }
  details[open] > .group-summary::before { order: 1; margin-left: auto; }
}
@media (max-width: 380px) {
  .group-summary { padding: 10px; }
  .metrics { column-gap: 10px; }
}
</style>
