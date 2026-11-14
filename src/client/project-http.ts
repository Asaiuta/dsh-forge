export function endpoint(path: string, query = ''): string {
  const relative = path.replace(/^\/+/, '')
  const base = typeof document === 'undefined' ? `/${relative}` : new URL(relative, document.baseURI).pathname
  return query ? `${base}?${query}` : base
}
export async function jsonRequest<T>(path: string, query = '', body?: unknown, signal?: AbortSignal): Promise<T> {
  const response = await fetch(endpoint(path, query), { signal, headers: { accept: 'application/json', ...(body ? { 'content-type': 'application/json' } : {}) },
    ...(body ? { method: 'POST', body: JSON.stringify(body) } : {}) })
  let payload: any
  try { payload = JSON.parse(await response.text()) } catch { throw new Error(`HTTP ${response.status}`) }
  if (!response.ok || payload.ok !== true) throw new Error(payload.error ?? `HTTP ${response.status}`)
  return payload
}
