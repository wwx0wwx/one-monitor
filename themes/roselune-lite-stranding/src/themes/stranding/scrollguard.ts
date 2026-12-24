// Guards the map dossier's scroll-away close while focusServer() is smoothly
// scrolling from Chapter IV ("The servers") up to Chapter I ("The map").
// Without this, the first frame of smooth scroll fires `scroll` while the map
// is still above the viewport and immediately closes the newly opened dossier.

export interface ScrollGuardTarget {
  addEventListener(type: string, listener: EventListener, options?: AddEventListenerOptions | boolean): void
  removeEventListener(type: string, listener: EventListener, options?: EventListenerOptions | boolean): void
}

export interface ScrollGuard {
  active(): boolean
  begin(): void
  onScroll(inView: boolean): void
  clear(): void
}

export function createScrollGuard(
  target: ScrollGuardTarget | null = typeof window !== 'undefined' ? window : null,
  capMs = 2500,
  settleMs = 180,
): ScrollGuard {
  let guarding = false
  let capTimer: ReturnType<typeof setTimeout> | null = null
  let settleTimer: ReturnType<typeof setTimeout> | null = null

  const clear = () => {
    if (!guarding && capTimer === null && settleTimer === null) return
    guarding = false
    if (capTimer !== null) {
      clearTimeout(capTimer)
      capTimer = null
    }
    if (settleTimer !== null) {
      clearTimeout(settleTimer)
      settleTimer = null
    }
    if (target) {
      target.removeEventListener('scrollend', onDone)
      target.removeEventListener('wheel', onUserScroll)
      target.removeEventListener('touchstart', onUserScroll)
    }
  }

  const onDone: EventListener = () => clear()
  const onUserScroll: EventListener = () => clear()

  return {
    active: () => guarding,
    begin() {
      clear()
      guarding = true
      if (target) {
        target.addEventListener('scrollend', onDone, { once: true })
        target.addEventListener('wheel', onUserScroll, { once: true, passive: true })
        target.addEventListener('touchstart', onUserScroll, { once: true, passive: true })
      }
      capTimer = setTimeout(clear, capMs)
    },
    onScroll(inView: boolean) {
      if (!guarding) return
      if (inView) {
        if (settleTimer !== null) clearTimeout(settleTimer)
        settleTimer = setTimeout(clear, settleMs)
      }
    },
    clear,
  }
}
