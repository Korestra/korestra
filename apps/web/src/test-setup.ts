// SPDX-License-Identifier: Apache-2.0
// Some Node versions expose a broken global `localStorage` / `sessionStorage`
// (undefined, or without `clear`) that hides jsdom's own. Give the tests a
// working in-memory one whenever the global is not usable.
class MemoryStorage implements Storage {
  private data = new Map<string, string>()
  get length() {
    return this.data.size
  }
  clear() {
    this.data.clear()
  }
  getItem(key: string) {
    return this.data.has(key) ? (this.data.get(key) as string) : null
  }
  key(index: number) {
    return Array.from(this.data.keys())[index] ?? null
  }
  removeItem(key: string) {
    this.data.delete(key)
  }
  setItem(key: string, value: string) {
    this.data.set(key, String(value))
  }
}

for (const name of ['localStorage', 'sessionStorage'] as const) {
  let usable = false
  try {
    usable = typeof globalThis[name]?.clear === 'function'
  } catch {
    usable = false
  }
  if (!usable) {
    const store = new MemoryStorage()
    Object.defineProperty(globalThis, name, { value: store, configurable: true, writable: true })
    if (typeof window !== 'undefined') {
      Object.defineProperty(window, name, { value: store, configurable: true, writable: true })
    }
  }
}
