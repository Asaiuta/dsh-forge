/**
 * dsh-forge — browser settings for tool surface and built-in write visibility.
 *
 * ## What this page is, and what it is not
 *
 * Tool settings use Save. HarnessMM controls save independently to their own host row.
 *
 * ## Why the page owns its own form
 *
 * The page reuses native controls while owning two persistence boundaries:
 * staged tool settings and immediately saved scheduler fields.
 * The host side (`src/http-plugin.ts`) persists them through
 * `configEditor.edit()`, which remounts the plugin row so the new tool surface
 * really is the registered one.
 *
 * ## Copy rule
 *
 * Label, current value, control, error. Nothing else — no rationale, no measured
 * numbers, no paragraph explaining why the switch exists.
 *
 * ## Two seats
 *
 * `settings.section` puts the page in the Settings panel's own navigation;
 * `plugins.row.config` (key `<package>#<row id>`) puts it behind the Plugins page's
 * **Configure** button for this bundle's row. Both render the same component: the
 * Shell passes `{ close }` for a section, and the row page passes
 * `view: 'summary'` for its one-liner or `view: 'page'` for the page itself.
 *
 * @module dsh-forge/client
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import type { Context } from '@deepseek-ai/cordis'
import { Button, IconInfoOutlineRegular, Tooltip } from '@deepseek-ai/dsh-client-ui-primitives'
import { NS, en, zh, type ForgeKey } from './locales.ts'
import { mountStyles } from './styles.ts'
import { LedgerTab, type LedgerTabProps } from './ledger-tab.tsx'

/** Required services: the slot registry and the dictionary the labels live in. */
export const inject = ['slots', 'locale']

/** The Loader row this page configures; also its `plugins.row.config` key prefix. */
const ROW_ID = 'dsh-forge'

/**
 * `<package name>#<row id>` — the seat the plugin manager looks up.
 *
 * Spelled out rather than built from {@link ROW_ID}: this string is what the
 * host keys the registration by, and the build asserts it is present in the
 * emitted bundle, which a template literal would make impossible.
 */
const ROW_KEY = 'dsh-forge#dsh-forge'

/** `settings.section` id; a fresh id is added beside the shipped rows. */
const SECTION_ID = 'dsh-forge'

/** Nav position after dsh-market (40), dsh-custom-header (50) and dsh-blackhole (55). */
const SECTION_ORDER = 60

/** `betterSidebar.registerTab` id; also the tab type the sidebar keys tabs by. */
const LEDGER_TAB_ID = 'forge:ledger'

/** better-sidebar's own Git tab id (its unified changes tab kept the old name). */
const BUILTIN_GIT_TAB = 'git'

/** Route served by `src/http-plugin.ts`. */
const CONFIG_PATH = '/forge-config'

interface Settings {
  hideBuiltinTools: boolean; governPack: boolean; statusCommand: boolean
  harnessmmEnabled: boolean; harnessmmSelector: 'abstain' | 'model'
  harnessmmAvailable: boolean; harnessmmActive: boolean
}
const harnessFields = (state: Settings) => ({ harnessmmEnabled: state.harnessmmEnabled,
  harnessmmSelector: state.harnessmmSelector,
  harnessmmAvailable: state.harnessmmAvailable, harnessmmActive: state.harnessmmActive })
type HarnessChange = { harnessmmEnabled: boolean } | { harnessmmSelector: Settings['harnessmmSelector'] }

type Translate = (key: ForgeKey) => string

/**
 * The slice of `dsh-better-sidebar`'s client service this plugin registers into.
 *
 * Restated structurally rather than imported: better-sidebar is an optional
 * neighbour, and importing its types would make this bundle unloadable — not
 * just unreachable — on every profile that does not have it installed.
 */
interface PluginSidebarService extends BetterSidebarService {
  /** Activates an open tab; a strict no-op for an unknown id. */
  activateTab?(tabId: string): void
  /** Opens (or reveals) a tab of a registered type in the active session. */
  openTab?(seed: { type: string; title?: string; path?: string }): void
}

/**
 * The door from our Git page to better-sidebar's own Git tab.
 *
 * Its id is `git` — kept from before that tab was widened into the unified
 * changes tab so persisted layouts survive. `openTab` is a silent no-op for a
 * type the user disabled and for a build that lacks it, so the presence and the
 * enabled flag are checked first and the result is reported instead of assumed.
 *
 * @returns a function that answers whether the tab was actually requested.
 */
function openBuiltinGitTab(sidebar: PluginSidebarService): () => boolean {
  return () => {
    try {
      // Only a DEFINITE absence refuses. A build too old to answer `getTab` is not
      // evidence that the tab is missing, and refusing there would strand the page
      // on the fallback forever.
      if (typeof sidebar.getTab === 'function' && sidebar.getTab(BUILTIN_GIT_TAB) === undefined) return false
      if (sidebar.isTabEnabled?.(BUILTIN_GIT_TAB) === false) return false
      if (typeof sidebar.openTab === 'function') { sidebar.openTab({ type: BUILTIN_GIT_TAB }); return true }
      if (typeof sidebar.activateTab === 'function') { sidebar.activateTab(BUILTIN_GIT_TAB); return true }
      return false
    } catch { return false }
  }
}

interface BetterSidebarService {
  registerTab(descriptor: {
    id: string
    title: () => string
    description: () => string
    order: number
    single: boolean
    component: (props: LedgerTabProps) => unknown
  }): () => void
}

/**
 * Resolve a route against the page's own base.
 *
 * The desktop shell serves the page from `dsh-app://` and the web shell from the
 * host's port; only a base-relative path works for both (same helper dsh-market
 * and dsh-blackhole use).
 */
const api = (path: string): string => {
  const relative = path.replace(/^\/+/, '')
  if (typeof document === 'undefined') return `/${relative}`
  return new URL(relative, document.baseURI).pathname
}

/** One round trip against the config route. */
async function request(init?: RequestInit): Promise<Settings> {
  const response = await fetch(api(CONFIG_PATH), {
    ...init,
    headers: { accept: 'application/json', ...(init?.headers ?? {}) },
  })
  const text = await response.text()
  let payload: unknown
  try {
    payload = JSON.parse(text)
  } catch {
    throw new Error(`HTTP ${response.status}`)
  }
  const record = payload as { ok?: boolean; error?: string; state?: Settings }
  if (!response.ok || record.ok !== true || record.state === undefined) {
    throw new Error(record.error ?? `HTTP ${response.status}`)
  }
  return record.state
}

/** Compare only what this page writes; a reordered array is not an edit. */
function signature(settings: Settings): string {
  return JSON.stringify({
    hideBuiltinTools: settings.hideBuiltinTools,
    governPack: settings.governPack,
    statusCommand: settings.statusCommand,
  })
}

/**
 * The page. Hooks are declared before the `summary` early return because the
 * plugin manager asks the same component for a one-liner.
 */
export function ForgeSettingsPage(props: { view?: string; t: Translate; close?: () => void }) {
  const { t } = props
  const [saved, setSaved] = useState<Settings | null>(null)
  const [draft, setDraft] = useState<Settings | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const togglePending = useRef(false)

  const load = useCallback(async () => {
    setBusy(true)
    setError(null)
    try {
      const state = await request()
      setSaved(state)
      setDraft(state)
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }, [])

  useEffect(() => {
    if (props.view === 'summary') return
    void load()
  }, [load, props.view])

  const dirty = useMemo(
    () => saved !== null && draft !== null && signature(saved) !== signature(draft),
    [saved, draft],
  )

  const patch = useCallback((next: Partial<Settings>) => {
    setDraft((current) => (current === null ? current : { ...current, ...next }))
    setNotice(null)
  }, [])

  const save = useCallback(async () => {
    if (draft === null) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      const state = await request({
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          hideBuiltinTools: draft.hideBuiltinTools,
          governPack: draft.governPack,
          statusCommand: draft.statusCommand,
        }),
      })
      setSaved(state)
      setDraft(state)
      setNotice(t('saved'))
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }, [draft, t])

  const saveHarness = useCallback(async (change: HarnessChange) => {
    if (busy || togglePending.current || !saved?.harnessmmAvailable) return
    togglePending.current = true
    setBusy(true); setError(null); setNotice(null)
    try {
      const state = await request({ method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify(change) })
      setSaved(current => current && { ...current, ...harnessFields(state) })
      setDraft(current => current && { ...current, ...harnessFields(state) })
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally { togglePending.current = false; setBusy(false) }
  }, [busy, saved, t])

  // A persisted setting is not proof of a mounted plugin. Only poll local HTTP
  // while a Loader transition is outstanding, preserving unsaved tool settings.
  useEffect(() => {
    if (busy || !saved?.harnessmmAvailable || saved.harnessmmEnabled === saved.harnessmmActive) return
    let cancelled = false, attempts = 0, timer: ReturnType<typeof setTimeout>
    const refresh = async () => {
      try {
        const state = await request()
        if (cancelled) return
        setSaved(current => current && { ...current, ...harnessFields(state) })
        setDraft(current => current && { ...current, ...harnessFields(state) })
        if (state.harnessmmEnabled === state.harnessmmActive) return
        if (++attempts < 10) timer = setTimeout(() => { void refresh() }, 300)
        else setError(t('harnessmmPendingError'))
      } catch (cause) { if (!cancelled) setError(cause instanceof Error ? cause.message : String(cause)) }
    }
    timer = setTimeout(() => { void refresh() }, 300)
    return () => { cancelled = true; clearTimeout(timer) }
  }, [busy, saved?.harnessmmAvailable, saved?.harnessmmEnabled, saved?.harnessmmActive, t])

  if (props.view === 'summary') return <>{t('summary')}</>

  const head = (
    <div className="dfg-head">
      <h2 className="dfg-title">{t('title')}</h2>
    </div>
  )

  if (draft === null || saved === null) {
    return (
      <div className="dfg-root">
        {head}
        {error === null ? <p className="dfg-status">{t('loading')}</p> : <p className="dfg-error">{error}</p>}
      </div>
    )
  }

  return (
    <div className="dfg-root">
      {head}
      <section className="dfg-card">
        <div className="dfg-field">
          <label className="dfg-label" htmlFor="dfg-hide-tools">
            <input id="dfg-hide-tools" type="checkbox" checked={draft.hideBuiltinTools}
              disabled={busy}
              onChange={(event) => { patch({ hideBuiltinTools: event.target.checked }) }} />
            {t('hideBuiltinTools')}
          </label>
        </div>

        <div className="dfg-field">
          <label className="dfg-label" htmlFor="dfg-govern-pack">
            <input id="dfg-govern-pack" type="checkbox" checked={draft.governPack}
              disabled={busy}
              onChange={(event) => { patch({ governPack: event.target.checked }) }} />
            {t('governPack')}
          </label>
        </div>

        <div className="dfg-field">
          <label className="dfg-label" htmlFor="dfg-status-command">
            <input id="dfg-status-command" type="checkbox" checked={draft.statusCommand}
              disabled={busy}
              onChange={(event) => { patch({ statusCommand: event.target.checked }) }} />
            {t('statusCommand')}
          </label>
        </div>

        <div className="dfg-footer">
          <Button variant="primary" disabled={busy || !dirty} onClick={() => { void save() }}>
            {t('save')}
          </Button>
          <Button disabled={busy || !dirty} onClick={() => { setDraft(saved); setError(null); setNotice(null) }}>
            {t('discard')}
          </Button>
        </div>

        <div className="dfg-harness">
          <div className="dfg-setting-row">
            <label className="dfg-label dfg-toggle" htmlFor="dfg-harnessmm">
              <input id="dfg-harnessmm" type="checkbox" role="switch" checked={saved.harnessmmEnabled}
                aria-checked={saved.harnessmmEnabled} aria-describedby="dfg-harnessmm-status"
                disabled={busy || !saved.harnessmmAvailable}
                onChange={(event) => { void saveHarness({ harnessmmEnabled: event.target.checked }) }} />
              {t('harnessmm')}
            </label>
            <Tooltip label={t('harnessmmHint')} openOnClick portal side="bottom" maxWidth={320}>
              <button type="button" className="dfg-info" aria-label={t('harnessmmInfo')}>
                <IconInfoOutlineRegular size={14} />
              </button>
            </Tooltip>
          </div>
          <p id="dfg-harnessmm-status" role="status"
            className={!saved.harnessmmAvailable || saved.harnessmmEnabled !== saved.harnessmmActive ? 'dfg-status' : 'dfg-sr-only'}>
            {t(!saved.harnessmmAvailable ? 'harnessmmUnavailable'
              : saved.harnessmmEnabled !== saved.harnessmmActive ? 'harnessmmPending'
                : saved.harnessmmActive ? 'harnessmmOn' : 'harnessmmOff')}
          </p>
          <div className="dfg-setting-row dfg-selector-row">
            <div className="dfg-setting-label">
              <label className="dfg-label" htmlFor="dfg-harnessmm-selector">{t('harnessmmSelector')}</label>
              <Tooltip label={t('harnessmmSelectorHint')} openOnClick portal side="bottom" maxWidth={320}>
                <button type="button" className="dfg-info" aria-label={t('harnessmmSelectorInfo')}>
                  <IconInfoOutlineRegular size={14} />
                </button>
              </Tooltip>
            </div>
            <select id="dfg-harnessmm-selector" className="dfg-select" value={saved.harnessmmSelector}
              disabled={busy || !saved.harnessmmAvailable}
              onChange={(event) => { void saveHarness({ harnessmmSelector: event.target.value as Settings['harnessmmSelector'] }) }}>
              <option value="abstain">{t('harnessmmSelectorAbstain')}</option>
              <option value="model">{t('harnessmmSelectorModel')}</option>
            </select>
          </div>
        </div>
        {error !== null
          ? <p className="dfg-error" role="alert">{error}</p>
          : notice !== null
            ? <p className="dfg-status" role="status">{notice}</p>
            : null}
      </section>
    </div>
  )
}

/**
 * Mount the page in both of its seats.
 *
 * The section is registered outright: its data comes from the plugin's own row,
 * which always exists while this bundle is loaded, so a host that fails to serve
 * the route should show the page's error line rather than hide the entry — that
 * is the difference between a diagnosable failure and a silent one. The row page
 * additionally waits for the plugin manager, because that slot only exists while
 * `client-ui-plugin-manager` is mounted.
 *
 * @param ctx - the browser plugin context.
 */
export function apply(ctx: Context): void {
  const t = ctx.locale.bind(NS) as Translate
  ctx.effect(() => ctx.locale.register(NS, { zh, en }), 'dsh-forge: dictionaries')
  ctx.effect(() => mountStyles(), 'dsh-forge: page styles')

  ctx.effect(() => ctx.slots.inject('settings.section', () => ctx.slots.register({
    name: 'settings.section',
    id: SECTION_ID,
    order: SECTION_ORDER,
    label: () => t('title'),
    locale: NS,
    inject: () => ({}),
  }, ForgeSettingsPage)), 'dsh-forge: settings section')

  ctx.effect(() => ctx.slots.inject('plugins.row.config', () => ctx.slots.register({
    name: 'plugins.row.config',
    key: ROW_KEY,
    locale: NS,
    inject: () => ({}),
  }, ForgeSettingsPage)), 'dsh-forge: row configuration page')

  // The ledger tab belongs to better-sidebar, not to this plugin's own seat:
  // it appears only where that plugin is mounted, and a profile without it
  // loses nothing but the tab. `inject` waits for the service instead of
  // declaring it required, which would keep the settings page from mounting on
  // every profile that does not run a sidebar.
  ctx.inject(['betterSidebar'], (scoped) => {
    const sidebar = (scoped as unknown as { betterSidebar?: BetterSidebarService }).betterSidebar
    if (sidebar === undefined) return
    // Built once, outside the component factory: the tab factory runs on every
    // render of this row, and a fresh opener each time would retrigger any
    // consumer effect keyed on it.
    const openGit = openBuiltinGitTab(sidebar)
    scoped.effect(() => sidebar.registerTab({
      id: LEDGER_TAB_ID,
      title: () => t('ledgerTitle'),
      description: () => t('ledgerSummary'),
      // After the builtin explorer/editor/changes rows (100 is the default).
      order: 70,
      single: true,
      component: (props: LedgerTabProps) => <LedgerTab {...props} openGitTab={openGit} />,
    }), 'dsh-forge: ledger tab')
  })
}
