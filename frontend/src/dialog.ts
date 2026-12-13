// CPR 让 iframe 随长列表增高，原生弹窗须在宿主当前可见的交集内居中
export function showDialog(dialog: HTMLDialogElement | null) {
  if (!dialog || dialog.open) return
  const root = document.documentElement
  let closed = false
  const viewport = new IntersectionObserver(([entry]) => {
    if (closed || !dialog.isConnected) { viewport.disconnect(); return }
    const { top, height } = entry.intersectionRect
    if (height <= 0) return
    viewport.disconnect()
    if (dialog.style.getPropertyValue('--visible-top') !== `${top}px` || dialog.style.getPropertyValue('--visible-height') !== `${height}px`) {
      bounds.disconnect()
      dialog.style.setProperty('--visible-top', `${top}px`)
      dialog.style.setProperty('--visible-height', `${height}px`)
    }
    if (!dialog.open) {
      dialog.showModal()
      dialog.scrollTop = 0
    }
    bounds.observe(dialog)
  })
  // 父页面滚动可能只改变交集位置，弹窗越界时再测量，避免轮询整个页面
  const bounds = new IntersectionObserver(([entry]) => {
    if (entry.intersectionRatio < 1 && dialog.open) viewport.observe(root)
  }, { threshold: 1 })
  dialog.addEventListener('close', () => {
    closed = true
    bounds.disconnect()
    viewport.disconnect()
  }, { once: true })
  viewport.observe(root)
}
