import React, { useEffect, useRef, useState } from 'react'
import { Button, Input } from '@deepseek-ai/dsh-client-ui-primitives'
import { jsonRequest } from './http'
import { InfoTip } from './info-tip'

interface Operation { id: string; tool: string; state: string; actor: string; agentName?: string; parentAgentName?: string; startedAt: number; finishedAt?: number; batches: number[]; note?: string; active: boolean; cancellable: boolean; cancelRequestedAt?: number }
interface Page { items: Operation[]; total: number; snapshot: string; nextCursor?: string }
interface Detail { operation: Operation; digest: string; receipt: { snapshot: string; text: string; offset: number; total: number; complete: boolean; nextOffset?: number } }
const states: Record<string, string> = { running: '进行中', completed: '已完成', committed: '已提交', rejected: '已拒绝', unknown: '待核对' }
const names: Record<string, string> = { ff_edit: '编辑', ff_file: '文件', ff_rollback: '回退' }
export function OperationsPanel({ workspace, sessionId, onBatch }: { workspace: string; sessionId: string; onBatch(batch: number): void }) {
  const [page, setPage] = useState<Page | null>(null), [detail, setDetail] = useState<Detail | null>(null), [query, setQuery] = useState('')
  const [listBusy, setListBusy] = useState(false), [detailBusy, setDetailBusy] = useState(false), [cancelBusy, setCancelBusy] = useState(false)
  const [error, setError] = useState(''), [confirmCancel, setConfirmCancel] = useState(false)
  const busy = listBusy || detailBusy || cancelBusy
  const epoch = useRef(0), selected = useRef(''), listRequest = useRef(0), detailRequest = useRef(0)
  const listController = useRef<AbortController | null>(null)
  const detailController = useRef<AbortController | null>(null)
  const cancelController = useRef<AbortController | null>(null)
  const busyRef = useRef(busy), confirmCancelRef = useRef(confirmCancel)
  const pageRef = useRef(page), detailRef = useRef(detail)
  busyRef.current = busy; confirmCancelRef.current = confirmCancel
  pageRef.current = page; detailRef.current = detail
  const params = (extra: Record<string, string> = {}) => new URLSearchParams({ sessionId, workspace, ...extra }).toString()
  async function list(more = false) {
    if (!sessionId || !workspace) { setPage(null); setListBusy(false); return }
    listController.current?.abort()
    const controller = new AbortController()
    listController.current = controller
    const generation = epoch.current, request = ++listRequest.current; setListBusy(true); setError('')
    try {
      const cursor = pageRef.current?.nextCursor
      const value = await jsonRequest<Page>('/forge-operations', params(more && cursor ? { cursor } : {}), undefined, controller.signal)
      if (!controller.signal.aborted && generation === epoch.current && request === listRequest.current) setPage(prior => more && prior ? { ...value, items: [...prior.items, ...value.items] } : value)
    } catch (cause) { if (!controller.signal.aborted && generation === epoch.current && request === listRequest.current) setError(String(cause instanceof Error ? cause.message : cause)) }
    finally {
      if (listController.current === controller) listController.current = null
      if (generation === epoch.current && request === listRequest.current) setListBusy(false)
    }
  }
  async function inspect(id: string, more = false) {
    if (!sessionId || !workspace) return
    detailController.current?.abort()
    const controller = new AbortController()
    detailController.current = controller
    const currentDetail = detailRef.current
    const generation = epoch.current, request = ++detailRequest.current; selected.current = id; setDetailBusy(true); setError(''); setConfirmCancel(false)
    if (currentDetail?.operation.id !== id) setDetail(null)
    try {
      const value = await jsonRequest<Detail>('/forge-operations', params({ operationId: id, ...(more && currentDetail?.receipt.nextOffset ? { offset: String(currentDetail.receipt.nextOffset), snapshot: currentDetail.receipt.snapshot } : {}) }), undefined, controller.signal)
      if (controller.signal.aborted || generation !== epoch.current || selected.current !== id || request !== detailRequest.current) return
      setDetail(prior => more && prior?.operation.id === id && prior.receipt.snapshot === value.receipt.snapshot ? { ...value, receipt: { ...value.receipt, offset: 0, text: prior.receipt.text + value.receipt.text } } : value)
      setPage(prior => prior ? { ...prior, items: prior.items.map(item => item.id === id ? value.operation : item) } : prior)
      if (currentDetail?.operation.active && !value.operation.active) void list()
    } catch (cause) { if (!controller.signal.aborted && generation === epoch.current && request === detailRequest.current && selected.current === id) setError(String(cause instanceof Error ? cause.message : cause)) }
    finally {
      if (detailController.current === controller) detailController.current = null
      if (generation === epoch.current && request === detailRequest.current) setDetailBusy(false)
    }
  }
  const inspectRef = useRef(inspect)
  inspectRef.current = inspect
  useEffect(() => {
    epoch.current++; selected.current = ''; setDetail(null); setPage(null); setQuery(''); setConfirmCancel(false); setDetailBusy(false); setCancelBusy(false)
    void list()
    return () => {
      epoch.current++
      listController.current?.abort(); listController.current = null
      detailController.current?.abort(); detailController.current = null
      cancelController.current?.abort(); cancelController.current = null
    }
  }, [workspace, sessionId])
  useEffect(() => {
    if (!detail?.operation.active) return
    const id = detail.operation.id
    const timer = setInterval(() => {
      if (!busyRef.current && !confirmCancelRef.current && detailRef.current?.operation.id === id && detailRef.current.operation.active) {
        void inspectRef.current(id)
      }
    }, 2000)
    return () => clearInterval(timer)
  }, [detail?.operation.id, detail?.operation.active])
  async function cancel() {
    const currentDetail = detailRef.current
    if (!currentDetail) return
    cancelController.current?.abort()
    const controller = new AbortController()
    cancelController.current = controller
    const generation = epoch.current; setCancelBusy(true); setError('')
    try {
      await jsonRequest('/forge-operations', '', { action: 'cancel', workspace, sessionId, operationId: currentDetail.operation.id }, controller.signal)
      if (!controller.signal.aborted && generation === epoch.current) { setConfirmCancel(false); await inspect(currentDetail.operation.id) }
    } catch (cause) { if (!controller.signal.aborted && generation === epoch.current) setError(String(cause instanceof Error ? cause.message : cause)) }
    finally {
      if (cancelController.current === controller) cancelController.current = null
      if (generation === epoch.current) setCancelBusy(false)
    }
  }
  return <section className="dfg-operations" aria-label="操作记录" aria-busy={busy}>
    <form className="dfg-operation-search" onSubmit={e => { e.preventDefault(); if (query.trim()) void inspect(query.trim()) }}>
      <label>操作 ID<Input value={query} onChange={e => setQuery(e.target.value)} maxLength={80} /></label>
      <Button type="submit" disabled={busy || !query.trim()}>查询</Button><Button type="button" disabled={busy} onClick={() => void list()}>刷新记录</Button>
      <InfoTip label="操作记录范围">记录带 operationId 的请求。普通施工批次在“变更”中查看。</InfoTip>
    </form>
    {error ? <p role="alert" className="dfg-error">{error}</p> : null}
    {!detail ? <><div className="dfg-operation-list">{page?.items.map(operation => <button type="button" key={operation.id} className="dfg-operation-row" disabled={busy} onClick={() => { setQuery(operation.id); void inspect(operation.id) }}>
      <span className="dfg-operation-name"><strong>{names[operation.tool] ?? operation.tool}</strong><span className={`dfg-op-state dfg-op-${operation.state}`}>{states[operation.state] ?? operation.state}</span></span>
      <span className="dfg-operation-id">{operation.id}</span><time>{new Date(operation.startedAt).toLocaleString()}</time>
    </button>)}</div>
    {page?.items.length === 0 ? <p className="dfg-empty">暂无操作记录</p> : null}
    {page?.nextCursor ? <Button disabled={busy} onClick={() => void list(true)}>加载更多记录</Button> : null}</> : null}
    {detail ? <section className="dfg-operation-detail" aria-label={`操作详情 ${detail.operation.id}`}>
      <div className="dfg-section-bar"><h4>{names[detail.operation.tool] ?? detail.operation.tool}</h4><span className={`dfg-op-state dfg-op-${detail.operation.state}`}>{states[detail.operation.state] ?? detail.operation.state}</span>
        <Button size="sm" disabled={busy} onClick={() => { selected.current = ''; setDetail(null); setConfirmCancel(false) }}>返回操作记录</Button></div>
      <dl className="dfg-record-fields"><dt>操作 ID</dt><dd>{detail.operation.id}</dd><dt>署名</dt><dd>{detail.operation.agentName ? `${detail.operation.parentAgentName ? `${detail.operation.parentAgentName} / ` : ''}${detail.operation.agentName}` : detail.operation.actor}</dd><dt>开始</dt><dd>{new Date(detail.operation.startedAt).toLocaleString()}</dd>
        {detail.operation.finishedAt ? <><dt>结束</dt><dd>{new Date(detail.operation.finishedAt).toLocaleString()}</dd></> : null}</dl>
      {detail.operation.state === 'unknown' ? <p role="status" className="dfg-consequence">结果未确认。先核对文件与批次，不要换操作 ID 重复提交。</p> : null}
      {detail.operation.note && detail.operation.state !== 'unknown' ? <p className="dfg-error dfg-break">{detail.operation.note}</p> : null}
      {detail.operation.batches.length ? <div className="dfg-actions">{detail.operation.batches.map(batch => <Button key={batch} onClick={() => onBatch(batch)}>查看批次 #{batch}</Button>)}</div> : null}
      {detail.operation.cancelRequestedAt ? <p role="status">已请求取消 · 以最终状态为准</p> : detail.operation.cancellable ? confirmCancel ? <div className="dfg-cancel-confirm"><p className="dfg-consequence">取消只停止后续执行，已提交的修改会保留。</p><div className="dfg-actions"><Button disabled={busy} onClick={() => void cancel()}>确认请求取消</Button><Button disabled={busy} onClick={() => setConfirmCancel(false)}>继续等待</Button></div></div> : <Button disabled={busy} onClick={() => setConfirmCancel(true)}>请求取消</Button> : null}
      <details><summary>回执{detail.receipt.complete ? '' : ' · 未载完'}</summary><pre className="dfg-diff dfg-wrap">{detail.receipt.text}</pre>{!detail.receipt.complete ? <Button disabled={busy} onClick={() => void inspect(detail.operation.id, true)}>载入后续回执</Button> : null}<Button disabled={busy} onClick={() => void inspect(detail.operation.id)}>重新读取回执</Button></details>
    </section> : null}
  </section>
}
