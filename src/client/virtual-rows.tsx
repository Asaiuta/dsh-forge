import React, { useEffect, useRef, useState } from 'react'
import { rowWindow } from './git-view-model'

/** The parent owns viewport height; only individual row heights are fixed. */
export function VirtualRows<T>({ rows, rowHeight, label, className = '', render, resetKey, table = false }: {
  rows: T[]; rowHeight: number; label: string; className?: string; resetKey?: string; table?: boolean
  render: (row: T, index: number) => React.ReactNode
}) {
  const element = useRef<HTMLDivElement>(null), focusRequest = useRef<number | null>(null)
  const [top, setTop] = useState(0), [measured, setMeasured] = useState(0)
  const window = rowWindow(rows.length, rowHeight, top, measured)
  useEffect(() => {
    const el = element.current
    if (!el) return
    setMeasured(el.clientHeight)
    const observer = new ResizeObserver(() => { setMeasured(el.clientHeight); setTop(el.scrollTop) })
    observer.observe(el); return () => observer.disconnect()
  }, [])
  useEffect(() => { if (element.current) element.current.scrollTop = 0; setTop(0) }, [resetKey])
  useEffect(() => {
    if (focusRequest.current === null) return
    const target = element.current?.querySelector<HTMLElement>(`[data-row-index="${focusRequest.current}"] button`)
    if (target) { target.focus({ preventScroll: true }); focusRequest.current = null }
  }, [window.start, window.end, top])
  return <div ref={element} className={`dfg-virtual ${className}`} tabIndex={0}
    role={table ? 'table' : 'list'} aria-label={label} aria-rowcount={table ? rows.length : undefined}
    onScroll={event => setTop(event.currentTarget.scrollTop)} onKeyDown={event => {
      if (table && ['ArrowDown', 'ArrowUp', 'PageDown', 'PageUp', 'Home', 'End'].includes(event.key)) {
        const el = event.currentTarget
        event.preventDefault()
        el.scrollTop = event.key === 'Home' ? 0 : event.key === 'End' ? el.scrollHeight : el.scrollTop + (event.key === 'ArrowDown' ? rowHeight : event.key === 'ArrowUp' ? -rowHeight : event.key === 'PageDown' ? el.clientHeight : -el.clientHeight)
        setTop(el.scrollTop); return
      }
      if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return
      const current = Number((event.target as HTMLElement).closest('[data-row-index]')?.getAttribute('data-row-index') ?? -1)
      const next = event.key === 'Home' ? 0 : event.key === 'End' ? rows.length - 1 : Math.max(0, Math.min(rows.length - 1, current + (event.key === 'ArrowDown' ? 1 : -1)))
      if (next < 0) return
      event.preventDefault()
      const target = element.current?.querySelector<HTMLElement>(`[data-row-index="${next}"] button`)
      if (target) target.focus()
      else if (element.current) { focusRequest.current = next; element.current.scrollTop = next * rowHeight; setTop(next * rowHeight) }
    }}>
    <div className="dfg-virtual-content">
      <div aria-hidden="true" style={{ height: window.before }}/>
      {rows.slice(window.start, window.end).map((row, offset) => <div key={window.start + offset} data-row-index={window.start + offset}
        role={table ? 'row' : 'listitem'} aria-rowindex={table ? window.start + offset + 1 : undefined}
        aria-posinset={table ? undefined : window.start + offset + 1} aria-setsize={table ? undefined : rows.length}
        style={{ height: rowHeight }} className="dfg-virtual-row">{render(row, window.start + offset)}</div>)}
      <div aria-hidden="true" style={{ height: window.after }}/>
    </div>
  </div>
}
