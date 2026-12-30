import { useCallback, useEffect, useMemo, useState } from 'react'

import { hermesApi } from '@/api/client'
import { Button } from '@/components/ui/button'

export interface MarketSection {
  id: string
  title: string
  status: string
  label: string
  description: string
  features?: string[]
}

export interface MarketProfile {
  name: string
  display_name?: string
  provider?: string
  model?: string
  models?: string[]
}

export interface MarketOverview {
  sections: MarketSection[]
  deploy: {
    title: string
    description: string
    reasoning_levels: string[]
    profiles: MarketProfile[]
  }
}

export interface MarketEntry {
  name: string
  title?: string
  description?: string
  repo: string
  sha?: string
  subdir?: string
  version?: string
  maintainer?: string
  tier?: string
  category?: string
  requires_hermes?: string
  docs_url?: string
  license?: string
  platforms?: string[]
  tools?: string[]
  hooks?: string[]
  requirements?: string[]
  tags?: string[]
  reference?: { repo?: string; sha?: string; subdir?: string; original?: string }
}

export interface MarketCatalog {
  entries: MarketEntry[]
  count: number
  source: string
  fetched_at?: number | null
  error?: string
}

export interface MarketCheck {
  id: string
  label: string
  passed: boolean
  detail: string
}

export interface MarketCandidate {
  dir: string
  name: string
  version: string
  description?: string
  entrypoint?: string
  isolation?: { verdict?: string; host_ready?: boolean; reasons?: string[] }
}

export interface MarketShare {
  path: string
  readme_preview: string
  reference_repo?: string
  shared_at?: number
}

export interface MarketDeployment {
  id: string
  status: string
  plugin?: { name?: string; title?: string; repo?: string; sha?: string; subdir?: string }
  profile?: string
  model?: string | null
  reasoning?: string | null
  exit_code?: number | null
  tested?: boolean
  installable?: boolean
  candidate?: MarketCandidate | null
  checks?: MarketCheck[]
  error?: string | null
  log_tail?: string
  can_install?: boolean
  installed?: boolean
  installed_key?: string | null
  share?: MarketShare | null
  created_at?: number
  finished_at?: number | null
}

export interface MarketDownloadResult {
  ok: boolean
  name: string
  repo: string
  sha: string
  subdir: string
  path: string
  source_path: string
  files: number
  manifest_description?: string
  reference?: { repo?: string; sha?: string; subdir?: string; original?: string }
}

function errorText(error: unknown): string {
  if (error instanceof Error) {
    return error.message
  }

  return String(error)
}

function withProfile(path: string, profile?: string | null): string {
  if (!profile) {
    return path
  }

  return `${path}${path.includes('?') ? '&' : '?'}profile=${encodeURIComponent(profile)}`
}

function matchesQuery(entry: MarketEntry, query: string): boolean {
  const terms = query
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)

  if (terms.length === 0) {
    return true
  }

  const haystack = [
    entry.name,
    entry.title,
    entry.description,
    entry.category,
    ...(entry.tags ?? [])
  ]
    .filter(Boolean)
    .join(' ')
    .toLowerCase()

  return terms.every(term => haystack.includes(term))
}

function shortSha(sha?: string): string {
  return sha ? sha.slice(0, 12) : 'HEAD'
}

function badgeClass(tone: 'neutral' | 'accent' | 'ok' | 'warn' | 'bad'): string {
  switch (tone) {
    case 'accent':
      return 'rounded-full bg-primary/15 px-2 py-0.5 text-[0.6875rem] font-medium text-primary'
    case 'ok':
      return 'rounded-full bg-emerald-500/15 px-2 py-0.5 text-[0.6875rem] font-medium text-emerald-600 dark:text-emerald-400'
    case 'warn':
      return 'rounded-full bg-amber-500/15 px-2 py-0.5 text-[0.6875rem] font-medium text-amber-600 dark:text-amber-400'
    case 'bad':
      return 'rounded-full bg-destructive/15 px-2 py-0.5 text-[0.6875rem] font-medium text-destructive'
    default:
      return 'rounded-full bg-(--ui-bg-quaternary) px-2 py-0.5 text-[0.6875rem] font-medium text-muted-foreground'
  }
}

export function HermexMarket({ profile }: { profile?: string | null }) {
  const [overview, setOverview] = useState<MarketOverview | null>(null)
  const [overviewError, setOverviewError] = useState<string | null>(null)
  const [catalog, setCatalog] = useState<MarketCatalog | null>(null)
  const [catalogError, setCatalogError] = useState<string | null>(null)
  const [catalogLoading, setCatalogLoading] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [query, setQuery] = useState('')
  const [downloads, setDownloads] = useState<Record<string, { ok: boolean; message: string }>>({})
  const [busyDownload, setBusyDownload] = useState<string | null>(null)
  const [jobs, setJobs] = useState<MarketDeployment[]>([])
  const [deployEntry, setDeployEntry] = useState<MarketEntry | null>(null)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [profileChoice, setProfileChoice] = useState('')
  const [modelChoice, setModelChoice] = useState('')
  const [reasoningChoice, setReasoningChoice] = useState('')
  const [overrideRepo, setOverrideRepo] = useState('')
  const [overrideSha, setOverrideSha] = useState('')
  const [overrideSubdir, setOverrideSubdir] = useState('')
  const [deploying, setDeploying] = useState(false)
  const [deployError, setDeployError] = useState<string | null>(null)
  const [active, setActive] = useState<MarketDeployment | null>(null)
  const [installing, setInstalling] = useState(false)
  const [sharing, setSharing] = useState(false)
  const [actionMessage, setActionMessage] = useState<string | null>(null)
  const [shareResult, setShareResult] = useState<MarketShare | null>(null)
  const [customName, setCustomName] = useState('')
  const [customRepo, setCustomRepo] = useState('')
  const [customSha, setCustomSha] = useState('')
  const [customSubdir, setCustomSubdir] = useState('')
  const [customBusy, setCustomBusy] = useState(false)

  const profileQuery = profile || null

  const loadOverview = useCallback(async () => {
    try {
      const data = await hermesApi<MarketOverview>({ path: '/api/market/overview' })
      setOverview(data)
      setOverviewError(null)
    } catch (error) {
      setOverviewError(errorText(error))
    }
  }, [])

  const loadCatalog = useCallback(
    async (refresh = false) => {
      if (refresh) {
        setRefreshing(true)
      } else {
        setCatalogLoading(true)
      }

      try {
        const path = withProfile(`/api/market/hermes/catalog${refresh ? '?refresh=1' : ''}`, profileQuery)
        const data = await hermesApi<MarketCatalog>({ path })
        setCatalog(data)
        setCatalogError(null)
      } catch (error) {
        setCatalogError(errorText(error))
      } finally {
        setCatalogLoading(false)
        setRefreshing(false)
      }
    },
    [profileQuery]
  )

  const loadJobs = useCallback(async () => {
    try {
      const data = await hermesApi<{ deployments?: MarketDeployment[] }>({
        path: withProfile('/api/market/deployments', profileQuery)
      })
      setJobs(Array.isArray(data?.deployments) ? data.deployments : [])
    } catch {
      // The deployment list is supplementary; individual job actions surface their own errors.
    }
  }, [profileQuery])

  useEffect(() => {
    void loadOverview()
    void loadCatalog(false)
    void loadJobs()
  }, [loadOverview, loadCatalog, loadJobs])

  useEffect(() => {
    if (!active || active.status !== 'running') {
      return
    }

    const jobId = active.id
    const jobProfile = active.profile || profileQuery
    let cancelled = false
    const timer = window.setTimeout(() => {
      void (async () => {
        try {
          const next = await hermesApi<MarketDeployment>({
            path: withProfile(`/api/market/deployments/${encodeURIComponent(jobId)}`, jobProfile)
          })
          if (!cancelled) {
            setActive(next)
            setDeployError(null)
            void loadJobs()
          }
        } catch (error) {
          if (!cancelled) {
            setDeployError(errorText(error))
          }
        }
      })()
    }, 1200)

    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [active, profileQuery, loadJobs])

  const openDeploy = useCallback(
    (entry: MarketEntry) => {
      const profiles = overview?.deploy.profiles ?? []
      const preferred = profile && profiles.some(item => item.name === profile) ? profile : (profiles[0]?.name ?? profile ?? '')
      setProfileChoice(preferred)
      setModelChoice('')
      setReasoningChoice('')
      setOverrideRepo(entry.repo ?? '')
      setOverrideSha(entry.sha ?? '')
      setOverrideSubdir(entry.subdir ?? '')
      setDeployEntry(entry)
      setDeployError(null)
      setDialogOpen(true)
    },
    [overview, profile]
  )

  const selectedProfileInfo = useMemo(() => {
    const profiles = overview?.deploy.profiles ?? []

    return profiles.find(item => item.name === profileChoice)
  }, [overview, profileChoice])

  const modelOptions = useMemo(() => {
    const models = [...(selectedProfileInfo?.models ?? [])]
    const current = selectedProfileInfo?.model

    if (current && !models.includes(current)) {
      models.unshift(current)
    }

    return models
  }, [selectedProfileInfo])

  const submitDeploy = useCallback(async () => {
    if (!deployEntry) {
      return
    }

    const repo = overrideRepo.trim() || deployEntry.repo
    const sha = overrideSha.trim()
    const subdir = overrideSubdir.trim()
    setDeploying(true)
    setDeployError(null)
    setActionMessage(null)
    setShareResult(null)

    try {
      const body = {
        plugin: {
          name: deployEntry.name,
          title: deployEntry.title,
          description: deployEntry.description,
          repo,
          ...(sha ? { sha } : {}),
          subdir
        },
        ...(profileChoice ? { profile: profileChoice } : {}),
        ...(modelChoice ? { model: modelChoice } : {}),
        ...(reasoningChoice ? { reasoning: reasoningChoice } : {})
      }
      const response = await hermesApi<MarketDeployment & { deployment?: MarketDeployment }>({
        path: withProfile('/api/market/deployments', profileChoice || profileQuery),
        method: 'POST',
        body
      })
      const job = response.deployment ?? response
      setActive(job)
      setDialogOpen(false)
      void loadJobs()
    } catch (error) {
      setDeployError(errorText(error))
    } finally {
      setDeploying(false)
    }
  }, [
    deployEntry,
    overrideRepo,
    overrideSha,
    overrideSubdir,
    profileChoice,
    modelChoice,
    reasoningChoice,
    profileQuery,
    loadJobs
  ])

  const runDownload = useCallback(
    async (body: Record<string, unknown>, label: string) => {
      setBusyDownload(label)
      setDownloads(previous => ({
        ...previous,
        [label]: { ok: true, message: 'Downloading from the pinned source…' }
      }))

      try {
        const result = await hermesApi<MarketDownloadResult>({
          path: withProfile('/api/market/hermes/download', profileQuery),
          method: 'POST',
          body
        })
        setDownloads(previous => ({
          ...previous,
          [label]: {
            ok: true,
            message: `Downloaded ${result.files} file${result.files === 1 ? '' : 's'} from ${result.repo}@${shortSha(result.sha)} to ${result.path}`
          }
        }))
      } catch (error) {
        setDownloads(previous => ({
          ...previous,
          [label]: { ok: false, message: errorText(error) }
        }))
      } finally {
        setBusyDownload(null)
      }
    },
    [profileQuery]
  )

  const formatDownloadBody = useCallback(
    (entry: MarketEntry) => ({
      name: entry.name,
      repo: entry.repo,
      ...(entry.sha ? { sha: entry.sha } : {}),
      ...(entry.subdir ? { subdir: entry.subdir } : {})
    }),
    []
  )

  const runInstall = useCallback(async () => {
    if (!active) {
      return
    }

    setInstalling(true)
    setActionMessage(null)

    try {
      const response = await hermesApi<{
        ok: boolean
        installed?: boolean
        installed_key?: string
        deployment?: MarketDeployment
      }>({
        path: withProfile(
          `/api/market/deployments/${encodeURIComponent(active.id)}/install`,
          active.profile || profileQuery
        ),
        method: 'POST'
      })
      if (response.deployment) {
        setActive(response.deployment)
      }
      setActionMessage(`Installed and enabled ${response.installed_key ?? response.deployment?.installed_key ?? 'plugin'}`)
      setDeployError(null)
      void loadJobs()
    } catch (error) {
      setDeployError(errorText(error))
    } finally {
      setInstalling(false)
    }
  }, [active, profileQuery, loadJobs])

  const runShare = useCallback(async () => {
    if (!active) {
      return
    }

    setSharing(true)
    setActionMessage(null)

    try {
      const response = await hermesApi<{
        ok: boolean
        path?: string
        readme_preview?: string
        reference_repo?: string
        share?: MarketShare
        deployment?: MarketDeployment
      }>({
        path: withProfile(
          `/api/market/deployments/${encodeURIComponent(active.id)}/share`,
          active.profile || profileQuery
        ),
        method: 'POST'
      })
      if (response.deployment) {
        setActive(response.deployment)
      }
      const share: MarketShare | null =
        response.share ??
        (response.path
          ? {
              path: response.path,
              readme_preview: response.readme_preview ?? '',
              reference_repo: response.reference_repo
            }
          : null)
      setShareResult(share)
      setActionMessage(share ? `Share layout prepared at ${share.path}` : 'Share layout prepared')
      setDeployError(null)
      void loadJobs()
    } catch (error) {
      setDeployError(errorText(error))
    } finally {
      setSharing(false)
    }
  }, [active, profileQuery, loadJobs])

  const openJob = useCallback(
    async (job: MarketDeployment) => {
      setActionMessage(null)
      setShareResult(job.share ?? null)
      setDeployError(null)

      try {
        const fresh = await hermesApi<MarketDeployment>({
          path: withProfile(
            `/api/market/deployments/${encodeURIComponent(job.id)}`,
            job.profile || profileQuery
          )
        })
        setActive(fresh)
      } catch (error) {
        setActive(job)
        setDeployError(errorText(error))
      }
    },
    [profileQuery]
  )

  const entries = catalog?.entries ?? []
  const visibleEntries = useMemo(
    () => entries.filter(entry => matchesQuery(entry, query)),
    [entries, query]
  )
  const hermexSection = overview?.sections?.find(section => section.id === 'hermex')
  const hermesSection = overview?.sections?.find(section => section.id === 'hermes')
  const candidate = active?.candidate ?? null
  const canInstall = Boolean(active?.can_install ?? (active?.tested && active?.installable && candidate))
  const share = shareResult ?? active?.share ?? null

  return (
    <section className="hermex-market flex flex-col gap-5 rounded-lg border border-border bg-card p-4 text-sm">
      <header className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold">Hermex Market</h2>
          <p className="text-xs text-muted-foreground">
            Coming soon to Hermex and available now through direct Hermes downloads.
          </p>
        </div>
        {overviewError && (
          <div className="text-xs text-destructive" role="alert">
            Could not load market overview: {overviewError}
          </div>
        )}
      </header>

      {hermexSection && (
        <section className="rounded-md border border-border p-3" data-testid="market-hermex-section">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-sm font-semibold">{hermexSection.title}</h3>
            <span className={badgeClass('accent')}>{hermexSection.label || 'Coming soon'}</span>
            {hermexSection.status === 'coming_soon' && <span className={badgeClass('warn')}>Planned</span>}
          </div>
          <p className="mt-2 text-xs text-muted-foreground">{hermexSection.description}</p>
          {hermexSection.features && hermexSection.features.length > 0 && (
            <ul className="mt-2 list-disc pl-5 text-xs text-muted-foreground">
              {hermexSection.features.map(feature => (
                <li key={feature}>{feature}</li>
              ))}
            </ul>
          )}
        </section>
      )}

      <section className="rounded-md border border-border p-3" data-testid="market-hermes-section">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-sm font-semibold">{hermesSection?.title ?? 'Hermes'}</h3>
            <span className={badgeClass('ok')}>{hermesSection?.label ?? 'Direct downloads'}</span>
            {catalog && (
              <span className="text-xs text-muted-foreground">
                {catalog.count} plugin{catalog.count === 1 ? '' : 's'} · source: {catalog.source}
              </span>
            )}
          </div>
          <Button
            disabled={refreshing}
            onClick={() => void loadCatalog(true)}
            size="sm"
            variant="secondary"
          >
            {refreshing ? 'Refreshing…' : 'Refresh catalog'}
          </Button>
        </div>
        {hermesSection?.description && (
          <p className="mt-2 text-xs text-muted-foreground">{hermesSection.description}</p>
        )}
        {overview?.deploy?.description && (
          <p className="mt-1 text-xs text-muted-foreground">{overview.deploy.description}</p>
        )}
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <input
            aria-label="Search Hermes plugins"
            className="min-w-[220px] flex-1 rounded-md border border-border bg-background px-3 py-1.5 text-sm"
            onChange={event => setQuery(event.target.value)}
            placeholder="Search Hermes plugins"
            type="search"
            value={query}
          />
          <span className="text-xs text-muted-foreground">
            {visibleEntries.length} shown
          </span>
        </div>
        {catalog && catalog.error && (
          <div className="mt-3 rounded-md border border-amber-500/40 p-2 text-xs text-amber-700 dark:text-amber-400" role="alert">
            Catalog refresh failed: {catalog.error}
          </div>
        )}
        {catalogError && (
          <div className="mt-3 rounded-md border border-destructive/40 p-2 text-xs text-destructive" role="alert">
            Could not load the Hermes catalog: {catalogError}
          </div>
        )}
        {catalogLoading && !catalog && (
          <p className="mt-3 text-xs text-muted-foreground">Loading Hermes catalog…</p>
        )}
        {!catalogLoading && catalog && visibleEntries.length === 0 && (
          <p className="mt-3 text-xs text-muted-foreground">No Hermes plugins match this search.</p>
        )}
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          {visibleEntries.map(entry => {
            const download = downloads[entry.name]
            const busy = busyDownload === entry.name

            return (
              <article
                className="flex flex-col gap-2 rounded-md border border-border p-3"
                data-testid={`market-entry-${entry.name}`}
                key={entry.name}
              >
                <div className="flex flex-wrap items-center gap-2">
                  <h4 className="text-sm font-semibold">{entry.title || entry.name}</h4>
                  {entry.tier && <span className={badgeClass(entry.tier === 'official' ? 'ok' : 'neutral')}>{entry.tier}</span>}
                  {entry.version && <span className={badgeClass('neutral')}>v{entry.version}</span>}
                  {entry.category && <span className={badgeClass('neutral')}>{entry.category}</span>}
                </div>
                <p className="text-xs text-muted-foreground">{entry.description || 'No description provided.'}</p>
                <div className="break-all font-mono text-[0.6875rem] text-muted-foreground">
                  {entry.repo}@{shortSha(entry.sha)}
                  {entry.subdir ? `#${entry.subdir}` : ''}
                </div>
                <div className="flex flex-wrap gap-1 text-[0.6875rem] text-muted-foreground">
                  {entry.maintainer && <span>Maintainer: {entry.maintainer}</span>}
                  {entry.requires_hermes && <span>· Requires Hermes {entry.requires_hermes}</span>}
                  {entry.license && <span>· {entry.license}</span>}
                </div>
                {(entry.tools?.length || entry.hooks?.length) && (
                  <div className="text-[0.6875rem] text-muted-foreground">
                    {entry.tools && entry.tools.length > 0 && <div>Tools: {entry.tools.join(', ')}</div>}
                    {entry.hooks && entry.hooks.length > 0 && <div>Hooks: {entry.hooks.join(', ')}</div>}
                  </div>
                )}
                <div className="mt-auto flex flex-wrap items-center gap-2 pt-1">
                  <Button
                    disabled={busy}
                    onClick={() => void runDownload(formatDownloadBody(entry), entry.name)}
                    size="sm"
                    variant="secondary"
                  >
                    {busy ? 'Downloading…' : 'Download'}
                  </Button>
                  <Button onClick={() => openDeploy(entry)} size="sm" variant="outline">
                    Deploy agent
                  </Button>
                </div>
                {download && (
                  <div
                    className={`text-[0.6875rem] ${download.ok ? 'text-muted-foreground' : 'text-destructive'}`}
                    role={download.ok ? 'status' : 'alert'}
                  >
                    {download.ok ? download.message : `Download failed: ${download.message}`}
                  </div>
                )}
              </article>
            )
          })}
        </div>

        <details className="mt-4 rounded-md border border-border p-3">
          <summary className="cursor-pointer text-xs font-medium">Custom source (repo, SHA, subdirectory)</summary>
          <div className="mt-3 grid gap-2 md:grid-cols-2">
            <label className="flex flex-col gap-1 text-xs">
              Name
              <input
                className="rounded-md border border-border bg-background px-2 py-1 text-sm"
                onChange={event => setCustomName(event.target.value)}
                placeholder="plugin-name"
                value={customName}
              />
            </label>
            <label className="flex flex-col gap-1 text-xs">
              Repo URL
              <input
                className="rounded-md border border-border bg-background px-2 py-1 text-sm"
                onChange={event => setCustomRepo(event.target.value)}
                placeholder="https://github.com/owner/repo"
                value={customRepo}
              />
            </label>
            <label className="flex flex-col gap-1 text-xs">
              Commit SHA (40 hex, optional)
              <input
                className="rounded-md border border-border bg-background px-2 py-1 font-mono text-sm"
                onChange={event => setCustomSha(event.target.value)}
                placeholder="40-character commit"
                value={customSha}
              />
            </label>
            <label className="flex flex-col gap-1 text-xs">
              Subdirectory (optional)
              <input
                className="rounded-md border border-border bg-background px-2 py-1 font-mono text-sm"
                onChange={event => setCustomSubdir(event.target.value)}
                placeholder="plugins/name"
                value={customSubdir}
              />
            </label>
          </div>
          <div className="mt-3 flex flex-wrap items-center gap-2">
            <Button
              disabled={customBusy || !customRepo.trim()}
              onClick={() => {
                const entry: MarketEntry = {
                  name: customName.trim() || 'custom-plugin',
                  repo: customRepo.trim(),
                  ...(customSha.trim() ? { sha: customSha.trim() } : {}),
                  ...(customSubdir.trim() ? { subdir: customSubdir.trim() } : {})
                }
                void runDownload(formatDownloadBody(entry), '__custom__')
              }}
              size="sm"
              variant="secondary"
            >
              {customBusy ? 'Downloading…' : 'Download custom source'}
            </Button>
            <Button
              disabled={!customRepo.trim()}
              onClick={() => {
                const entry: MarketEntry = {
                  name: customName.trim() || 'custom-plugin',
                  repo: customRepo.trim(),
                  ...(customSha.trim() ? { sha: customSha.trim() } : {}),
                  ...(customSubdir.trim() ? { subdir: customSubdir.trim() } : {})
                }
                openDeploy(entry)
              }}
              size="sm"
              variant="outline"
            >
              Deploy agent for custom source
            </Button>
          </div>
          {downloads.__custom__ && (
            <div
              className={`mt-2 text-xs ${downloads.__custom__.ok ? 'text-muted-foreground' : 'text-destructive'}`}
              role={downloads.__custom__.ok ? 'status' : 'alert'}
            >
              {downloads.__custom__.ok ? downloads.__custom__.message : `Download failed: ${downloads.__custom__.message}`}
            </div>
          )}
        </details>
      </section>

      {active && (
        <section className="rounded-md border border-border p-3" data-testid="market-deployment-panel">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <h3 className="text-sm font-semibold">
                Deployment {active.plugin?.name ?? active.id}
              </h3>
              <span
                className={badgeClass(
                  active.status === 'succeeded'
                    ? 'ok'
                    : active.status === 'failed' || active.status === 'cancelled'
                      ? 'bad'
                      : 'warn'
                )}
              >
                {active.status}
              </span>
              {active.tested && <span className={badgeClass('ok')}>Tested</span>}
              {canInstall && <span className={badgeClass('ok')}>Installable</span>}
              {active.installed && <span className={badgeClass('ok')}>Installed</span>}
            </div>
            <div className="text-[0.6875rem] text-muted-foreground">
              id: {active.id}
              {active.profile ? ` · profile: ${active.profile}` : ''}
              {active.model ? ` · model: ${active.model}` : ''}
              {active.reasoning ? ` · reasoning: ${active.reasoning}` : ''}
              {active.exit_code !== null && active.exit_code !== undefined ? ` · exit: ${active.exit_code}` : ''}
            </div>
          </div>

          {active.error && (
            <div className="mt-2 rounded-md border border-destructive/40 p-2 text-xs text-destructive" role="alert">
              {active.error}
            </div>
          )}
          {deployError && (
            <div className="mt-2 rounded-md border border-destructive/40 p-2 text-xs text-destructive" role="alert">
              {deployError}
            </div>
          )}
          {actionMessage && (
            <div className="mt-2 text-xs text-muted-foreground" role="status">
              {actionMessage}
            </div>
          )}

          <div className="mt-3">
            <h4 className="text-xs font-medium">Test checks</h4>
            {active.checks && active.checks.length > 0 ? (
              <ul className="mt-1 flex flex-col gap-1 text-xs">
                {active.checks.map(check => (
                  <li className="flex items-start gap-2" key={check.id}>
                    <span className={check.passed ? 'text-emerald-600 dark:text-emerald-400' : 'text-destructive'}>
                      {check.passed ? 'PASS' : 'FAIL'}
                    </span>
                    <span>
                      <strong>{check.label}:</strong> {check.detail}
                    </span>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="text-xs text-muted-foreground">No checks recorded yet.</p>
            )}
          </div>

          {candidate && (
            <div className="mt-2 text-xs text-muted-foreground">
              Candidate: {candidate.name} v{candidate.version} — {candidate.dir}
            </div>
          )}

          <div className="mt-3 flex flex-wrap items-center gap-2">
            <Button
              disabled={!canInstall || installing || Boolean(active.installed)}
              onClick={() => void runInstall()}
              size="sm"
            >
              {installing ? 'Installing…' : active.installed ? 'Installed' : 'Install'}
            </Button>
            <Button
              disabled={!candidate || sharing}
              onClick={() => void runShare()}
              size="sm"
              variant="secondary"
            >
              {sharing ? 'Preparing share…' : 'Share'}
            </Button>
            <Button
              onClick={() => void openJob(active)}
              size="sm"
              variant="outline"
            >
              Refresh status
            </Button>
          </div>

          {share && (
            <div className="mt-3 rounded-md border border-border p-2" data-testid="market-share-result">
              <div className="break-all text-xs">
                <strong>Share layout:</strong> {share.path}
              </div>
              {share.reference_repo && (
                <div className="mt-1 break-all text-[0.6875rem] text-muted-foreground">
                  Source reference: {share.reference_repo}
                </div>
              )}
              {share.readme_preview && (
                <pre className="mt-2 max-h-64 overflow-auto whitespace-pre-wrap rounded bg-(--ui-bg-quaternary) p-2 text-[0.6875rem]">
                  {share.readme_preview}
                </pre>
              )}
            </div>
          )}

          <div className="mt-3">
            <h4 className="text-xs font-medium">Agent log</h4>
            <pre className="mt-1 max-h-56 overflow-auto whitespace-pre-wrap rounded bg-(--ui-bg-quaternary) p-2 font-mono text-[0.6875rem]">
              {active.log_tail || 'No agent output yet.'}
            </pre>
          </div>
        </section>
      )}

      {jobs.length > 0 && (
        <section className="rounded-md border border-border p-3">
          <h3 className="text-sm font-semibold">Recent deployments</h3>
          <ul className="mt-2 flex flex-col gap-1">
            {jobs.slice(0, 10).map(job => (
              <li key={job.id}>
                <button
                  className="flex w-full flex-wrap items-center gap-2 rounded px-2 py-1 text-left text-xs hover:bg-(--chrome-action-hover)"
                  onClick={() => void openJob(job)}
                  type="button"
                >
                  <span className="font-medium">{job.plugin?.name ?? job.id}</span>
                  <span className={badgeClass(job.status === 'succeeded' ? 'ok' : job.status === 'failed' ? 'bad' : 'warn')}>
                    {job.status}
                  </span>
                  {job.installed && <span className={badgeClass('ok')}>installed</span>}
                  <span className="truncate text-muted-foreground">{job.id}</span>
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}

      {dialogOpen && deployEntry && (
        <div
          aria-label="Deploy agent dialog"
          aria-modal="true"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4"
          role="dialog"
        >
          <div className="max-h-[90vh] w-full max-w-2xl overflow-y-auto rounded-lg border border-border bg-card p-4 text-sm shadow-lg">
            <div className="flex items-start justify-between gap-2">
              <div>
                <h3 className="text-base font-semibold">Deploy an agent to rebuild {deployEntry.title || deployEntry.name}</h3>
                <p className="mt-1 text-xs text-muted-foreground">
                  The agent audits the original plugin, rebuilds it for Hermex in an isolated workspace, and tests the
                  candidate before Install is enabled.
                </p>
              </div>
              <Button onClick={() => setDialogOpen(false)} size="sm" variant="ghost">
                Close
              </Button>
            </div>

            <div className="mt-4 grid gap-3 md:grid-cols-2">
              <label className="flex flex-col gap-1 text-xs" htmlFor="market-deploy-profile">
                Profile
                <select
                  className="rounded-md border border-border bg-background px-2 py-1.5 text-sm"
                  id="market-deploy-profile"
                  onChange={event => {
                    setProfileChoice(event.target.value)
                    setModelChoice('')
                  }}
                  value={profileChoice}
                >
                  {(overview?.deploy.profiles ?? []).map(item => (
                    <option key={item.name} value={item.name}>
                      {item.display_name && item.display_name !== item.name
                        ? `${item.display_name} (${item.name})`
                        : item.name}
                    </option>
                  ))}
                  {(overview?.deploy.profiles ?? []).length === 0 && (
                    <option value={profileChoice}>{profileChoice || 'default'}</option>
                  )}
                </select>
              </label>

              <label className="flex flex-col gap-1 text-xs" htmlFor="market-deploy-model">
                Model
                <select
                  className="rounded-md border border-border bg-background px-2 py-1.5 text-sm"
                  id="market-deploy-model"
                  onChange={event => setModelChoice(event.target.value)}
                  value={modelChoice}
                >
                  <option value="">
                    Profile default{selectedProfileInfo?.model ? ` (${selectedProfileInfo.model})` : ''}
                  </option>
                  {modelOptions.map(model => (
                    <option key={model} value={model}>
                      {model}
                    </option>
                  ))}
                </select>
              </label>

              <label className="flex flex-col gap-1 text-xs" htmlFor="market-deploy-reasoning">
                Reasoning
                <select
                  className="rounded-md border border-border bg-background px-2 py-1.5 text-sm"
                  id="market-deploy-reasoning"
                  onChange={event => setReasoningChoice(event.target.value)}
                  value={reasoningChoice}
                >
                  <option value="">Profile default</option>
                  {(overview?.deploy.reasoning_levels ?? []).map(level => (
                    <option key={level} value={level}>
                      {level}
                    </option>
                  ))}
                </select>
              </label>

              <div className="flex flex-col gap-1 text-xs">
                Source reference
                <div className="break-all rounded-md border border-border bg-background px-2 py-1.5 font-mono text-[0.6875rem] text-muted-foreground">
                  {deployEntry.repo}@{shortSha(deployEntry.sha)}
                  {deployEntry.subdir ? `#${deployEntry.subdir}` : ''}
                </div>
              </div>
            </div>

            <details className="mt-3 rounded-md border border-border p-2">
              <summary className="cursor-pointer text-xs font-medium">Override source (optional)</summary>
              <div className="mt-2 grid gap-2 md:grid-cols-3">
                <label className="flex flex-col gap-1 text-xs">
                  Repo
                  <input
                    className="rounded-md border border-border bg-background px-2 py-1 font-mono text-xs"
                    onChange={event => setOverrideRepo(event.target.value)}
                    value={overrideRepo}
                  />
                </label>
                <label className="flex flex-col gap-1 text-xs">
                  SHA
                  <input
                    className="rounded-md border border-border bg-background px-2 py-1 font-mono text-xs"
                    onChange={event => setOverrideSha(event.target.value)}
                    value={overrideSha}
                  />
                </label>
                <label className="flex flex-col gap-1 text-xs">
                  Subdir
                  <input
                    className="rounded-md border border-border bg-background px-2 py-1 font-mono text-xs"
                    onChange={event => setOverrideSubdir(event.target.value)}
                    value={overrideSubdir}
                  />
                </label>
              </div>
            </details>

            <div className="mt-3 rounded-md border border-border p-2 text-xs text-muted-foreground">
              <strong>Workflow:</strong> audit the original plugin → map features to the Hermex native plugin API →
              implement <code>plugins/&lt;slug&gt;/</code> with a valid Hermex <code>plugin.yaml</code>, README provenance,
              and tests → validate the manifest and host audit → run tests → mark installable only when every check
              passes. Install is enabled only after real validation.
            </div>

            {deployError && (
              <div className="mt-3 rounded-md border border-destructive/40 p-2 text-xs text-destructive" role="alert">
                {deployError}
              </div>
            )}

            <div className="mt-4 flex flex-wrap items-center justify-end gap-2">
              <Button disabled={deploying} onClick={() => setDialogOpen(false)} size="sm" variant="outline">
                Cancel
              </Button>
              <Button disabled={deploying} onClick={() => void submitDeploy()} size="sm">
                {deploying ? 'Deploying agent…' : 'Deploy agent'}
              </Button>
            </div>
          </div>
        </div>
      )}
    </section>
  )
}

export default HermexMarket
