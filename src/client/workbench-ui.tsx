import React from 'react'
import { InfoTip } from './info-tip'

export function Glyph({ name, className = '' }: { name: 'check' | 'circle' | 'arrow' | 'blocked' | 'edit' | 'plus' | 'file' | 'user' | 'refresh' | 'more' | 'filter' | 'search' | 'chevron' | 'undo' | 'branch' | 'external' | 'folder' | 'list' | 'close'; className?: string }) {
  const shapes = {
    branch: <><circle cx="6" cy="4" r="2"/><circle cx="6" cy="16" r="2"/><circle cx="15" cy="5" r="2"/><path d="M6 6v8m9-7c0 5-9 2-9 7"/></>,
    external: <><path d="M11 3h6v6m0-6-9 9M8 4H4v12h12v-4"/></>,
    folder: <path d="M2 5h6l2 2h8v10H2Z"/>,
    list: <path d="M3 5h2m3 0h9M3 10h2m3 0h9M3 15h2m3 0h9"/>,
    close: <path d="m5 5 10 10M5 15 15 5"/>,
    check: <><circle cx="10" cy="10" r="7"/><path d="m6.5 10 2.3 2.4 4.7-5"/></>,
    circle: <circle cx="10" cy="10" r="7"/>,
    arrow: <path d="M3 10h13m-5-5 5 5-5 5"/>,
    blocked: <><circle cx="10" cy="10" r="7"/><path d="m5 5 10 10"/></>,
    edit: <><path d="m4 12 8-8 4 4-8 8-5 1 1-5Z"/><path d="m10 6 4 4"/></>,
    plus: <><circle cx="10" cy="10" r="7"/><path d="M10 6v8M6 10h8"/></>,
    file: <><path d="M5 2.5h7l3.5 3.5v11.5H5Z"/><path d="M12 2.5v4h3.5M8 10h5M8 13h5"/></>,
    user: <><circle cx="10" cy="6" r="3"/><path d="M4 18v-2a6 6 0 0 1 12 0v2"/></>,
    refresh: <><path d="M16.5 7a7 7 0 0 0-12-2L2.5 7M3.5 13a7 7 0 0 0 12 2l2-2"/><path d="M2.5 2.5V7H7m10.5 10.5V13H13"/></>,
    more: <><circle cx="4" cy="10" r=".8"/><circle cx="10" cy="10" r=".8"/><circle cx="16" cy="10" r=".8"/></>,
    filter: <path d="M3 5h14M6 10h8M8 15h4"/>,
    search: <><circle cx="8.5" cy="8.5" r="5.5"/><path d="m13 13 4 4"/></>,
    chevron: <path d="m6 8 4 4 4-4"/>,
    undo: <><path d="M3 9h8a5 5 0 0 1 0 10"/><path d="m7 4-5 5 5 5"/></>,
  }
  return <svg className={`dfg-glyph ${className}`} width="16" height="16" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true" focusable="false">{shapes[name]}</svg>
}
export function RelativeTime({ value }: { value?: number }) {
  if (!value || !Number.isFinite(value)) return null
  const seconds = Math.max(0, Math.floor((Date.now() - value) / 1000))
  const text = seconds < 60 ? '刚刚' : seconds < 3600 ? `${Math.floor(seconds / 60)}分钟前` : seconds < 86400 ? `${Math.floor(seconds / 3600)}小时前` : `${Math.floor(seconds / 86400)}天前`
  return <time dateTime={new Date(value).toISOString()} title={new Date(value).toLocaleString()}>{text}</time>
}
export interface LineCounts { added: number; deleted: number; unavailable: number }
export function LineCounts({ value }: { value?: LineCounts }) {
  if (!value) return null
  return <span className="dfg-line-counts" aria-label={`新增 ${value.added} 行，删除 ${value.deleted} 行${value.unavailable ? `，${value.unavailable} 处无法统计` : ''}`}>
    {value.added > 0 ? <span className="dfg-count-add">+{value.added}</span> : null}{value.deleted > 0 ? <span className="dfg-count-del">−{value.deleted}</span> : null}
    {value.unavailable ? <InfoTip label="行数统计不完整">{`${value.unavailable} 处变更为二进制、缺少快照或超出计算预算；增删行数只包含可统计部分。`}</InfoTip> : null}
  </span>
}
