<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import type { AccountGroup } from './api'

const props = withDefaults(defineProps<{ modelValue: string; groups: AccountGroup[]; ungrouped?: boolean }>(), { ungrouped: true })
const emit = defineEmits<{ 'update:modelValue': [id: string] }>()
const tags = computed(() => [
  { id: '', name: '全部' },
  ...(props.ungrouped ? [{ id: 'ungrouped', name: '未分组' }] : []),
  ...props.groups.map(({ id, name, enabled }) => ({ id, name: enabled === false ? `${name} · 已停用` : name })),
])
const list = ref<HTMLElement>()
// 下拉跳转时只滚动标签区，不移动页面或抢走焦点
watch([list, tags, () => props.modelValue], () => {
  const box = list.value
  const active = box?.querySelector<HTMLElement>('[aria-pressed="true"]')
  if (!box || !active) return
  if (active.offsetTop < box.scrollTop) box.scrollTop = active.offsetTop
  else if (active.offsetTop + active.offsetHeight > box.scrollTop + box.clientHeight) {
    box.scrollTop = active.offsetTop + active.offsetHeight - box.clientHeight
  }
}, { flush: 'post' })
</script>

<template>
  <div ref="list" class="group-tags" role="group" aria-label="按账号分组筛选">
    <button v-for="tag in tags" :key="tag.id" type="button" :title="tag.name"
      :aria-pressed="modelValue === tag.id" @click="emit('update:modelValue', tag.id)">{{ tag.name }}</button>
  </div>
</template>

<style scoped>
.group-tags {
  position: relative;
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  min-width: 0;
  max-height: 66px;
  overflow-y: auto;
}
.group-tags button {
  display: block;
  max-width: min(100%, 18em);
  min-height: 30px;
  padding: 4px 11px;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
  border-radius: 999px;
  font-size: 12.5px;
  color: var(--text-secondary);
  background: var(--surface);
}
.group-tags button:hover { background: var(--surface-hover); color: var(--text); }
.group-tags button[aria-pressed=true] {
  font-weight: 650;
  color: var(--primary);
  background: var(--tint);
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--primary) 34%, transparent);
}
.group-tags button[aria-pressed=true]:hover { background: var(--tint-strong); }
.group-tags button:focus-visible { outline-offset: -2px; }
</style>
