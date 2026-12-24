// The servers chapter's list layout: entries reused by id and placed in the
// given order. Extracted from stranding.ts so its DOM behaviour can be tested
// directly. A detached element — or one living under another parent — counts
// as needing insertion even when its nextSibling happens to equal the anchor:
// a fresh first card in an empty box was once skipped that way and the second
// card then threw NotFoundError from insertBefore (issue #11).

export function layoutSrv<T>(
  box: HTMLElement,
  list: T[],
  keyOf: (item: T) => number,
  keep: Map<number, HTMLElement>,
  make: (item: T) => HTMLElement,
  fill: (el: HTMLElement, item: T) => void,
) {
  const ids = new Set(list.map((x) => keyOf(x)))
  for (const [id, el] of keep) {
    if (!ids.has(id)) {
      el.remove()
      keep.delete(id)
    }
  }
  // anything in the box that is neither a kept entry nor the list's head row
  for (const c of [...box.children]) {
    const el = c as HTMLElement
    const raw = el.dataset.id
    if (raw === undefined) {
      if (!el.classList.contains('sd-srv-head')) c.remove()
    } else if (!keep.has(Number(raw))) c.remove()
  }
  let next: HTMLElement | null = null
  for (const item of [...list].reverse()) {
    const key = keyOf(item)
    let el = keep.get(key)
    if (!el) {
      el = make(item)
      keep.set(key, el)
    }
    // parentNode is part of the test: a detached element's nextSibling is null,
    // which once read as "already last in the box" and left it out of the DOM
    if (el.nextSibling !== next || el.parentNode !== box) box.insertBefore(el, next)
    fill(el, item)
    next = el
  }
}
