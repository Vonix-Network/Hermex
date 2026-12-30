import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from 'vitest'

import type * as ApiClientModule from '@/api/client'

vi.mock('@/api/client', async importOriginal => {
  const actual = await importOriginal<typeof ApiClientModule>()

  return { ...actual, hermesApi: vi.fn() }
})

import { hermesApi } from '@/api/client'
import { fetchCatalog } from '../catalog/catalog-data'

import { HermexMarket } from './hermex-market'

const SHA = 'a'.repeat(40)
const ENTRY = {
  name: 'security-guidance',
  title: 'Security Guidance',
  description: 'Append security warnings to file-write tool results.',
  repo: 'https://github.com/NousResearch/hermes-agent',
  sha: SHA,
  subdir: 'plugins/security-guidance',
  version: '0.1.0',
  maintainer: 'NousResearch',
  tier: 'official',
  category: 'security',
  requires_hermes: '>=0.17',
  license: 'Apache-2.0',
  tools: ['security_tool'],
  hooks: ['pre_tool_call'],
  tags: ['security']
}

const OVERVIEW = {
  sections: [
    {
      id: 'hermex',
      title: 'Hermex',
      status: 'coming_soon',
      label: 'Coming soon',
      description: 'Native Hermex plugins are coming soon.',
      features: ['Verified Hermex plugins', 'Agent blueprints', 'One-click deploys', 'Sharing']
    },
    {
      id: 'hermes',
      title: 'Hermes',
      status: 'available',
      label: 'Direct downloads',
      description: 'Download Hermes plugins directly.'
    }
  ],
  deploy: {
    title: 'Deploy an agent',
    description: 'Rebuild and test before installing.',
    reasoning_levels: ['none', 'low', 'medium', 'high', 'max'],
    profiles: [
      { name: 'default', display_name: 'Default', provider: 'openrouter', model: 'model-a', models: ['model-a', 'model-b'] }
    ]
  }
}

const CATALOG = {
  entries: [ENTRY],
  count: 1,
  source: 'builtin',
  fetched_at: null
}

const JOB = {
  id: 'dep-1',
  status: 'succeeded',
  plugin: { name: 'security-guidance', title: 'Security Guidance', repo: ENTRY.repo, sha: SHA, subdir: ENTRY.subdir },
  profile: 'default',
  model: 'model-a',
  reasoning: 'high',
  exit_code: 0,
  tested: true,
  installable: true,
  candidate: { dir: '/tmp/jobs/dep-1/candidate', name: 'security-guidance', version: '1.0.0' },
  checks: [{ id: 'manifest', label: 'Valid Hermex manifest', passed: true, detail: 'security-guidance v1.0.0' }],
  log_tail: 'agent finished',
  can_install: true,
  installed: false,
  share: null
}

let mockApi: Mock

beforeEach(() => {
  mockApi = vi.mocked(hermesApi) as unknown as Mock
  mockApi.mockReset()
  mockApi.mockImplementation(async (request: { path: string; method?: string; body?: unknown }) => {
    const path = request.path
    const route = path.split('?')[0]
    const method = (request.method ?? 'GET').toUpperCase()

    if (route === '/api/market/overview') {
      return OVERVIEW
    }

    if (route === '/api/market/hermes/catalog') {
      return CATALOG
    }

    if (route === '/api/market/hermes/download') {
      return {
        ok: true,
        name: 'security-guidance',
        repo: ENTRY.repo,
        sha: SHA,
        subdir: ENTRY.subdir,
        path: '/tmp/market/downloads/security-guidance-aaaaaaaa',
        source_path: '/tmp/market/downloads/security-guidance-aaaaaaaa/source',
        files: 3
      }
    }

    if (route === '/api/market/deployments' && method === 'POST') {
      return { ok: true, ...JOB, deployment: JOB }
    }

    if (route === '/api/market/deployments' && method === 'GET') {
      return { deployments: [] }
    }

    if (route === '/api/market/deployments/dep-1/install') {
      return {
        ok: true,
        installed: true,
        installed_key: 'security-guidance',
        deployment: { ...JOB, installed: true, installed_key: 'security-guidance' }
      }
    }

    if (route === '/api/market/deployments/dep-1/share') {
      return {
        ok: true,
        path: '/tmp/market/shares/dep-1',
        readme_preview: '# Security Guidance\n\n## Provenance\nRebuilt for Hermex.',
        reference_repo: ENTRY.repo,
        deployment: {
          ...JOB,
          installed: true,
          share: {
            path: '/tmp/market/shares/dep-1',
            readme_preview: '# Security Guidance\n\n## Provenance\nRebuilt for Hermex.',
            reference_repo: ENTRY.repo
          }
        }
      }
    }

    if (route === '/api/market/deployments/dep-1') {
      return JOB
    }

    throw new Error(`unexpected API request: ${method} ${path}`)
  })
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

describe('HermexMarket', () => {
  it('shows the coming-soon Hermex section, downloads Hermes plugins, and deploys/tests/installs/shares', async () => {
    render(<HermexMarket profile="default" />)

    expect(await screen.findByText('Coming soon')).toBeTruthy()
    expect(screen.getByText('Verified Hermex plugins')).toBeTruthy()
    expect(screen.getByText('Security Guidance')).toBeTruthy()
    expect(screen.getByText(`${ENTRY.repo}@${SHA.slice(0, 12)}#plugins/security-guidance`)).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Download' }))
    expect(await screen.findByText(/Downloaded 3 files/)).toBeTruthy()
    expect(mockApi).toHaveBeenCalledWith(
      expect.objectContaining({
        path: '/api/market/hermes/download?profile=default',
        method: 'POST',
        body: expect.objectContaining({ name: 'security-guidance', repo: ENTRY.repo, sha: SHA })
      })
    )

    fireEvent.click(screen.getByRole('button', { name: 'Deploy agent' }))
    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByLabelText('Profile')).toBeTruthy()
    expect(within(dialog).getByLabelText('Model')).toBeTruthy()

    fireEvent.change(within(dialog).getByLabelText('Model'), { target: { value: 'model-b' } })
    fireEvent.change(within(dialog).getByLabelText('Reasoning'), { target: { value: 'high' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Deploy agent' }))

    const panel = await screen.findByTestId('market-deployment-panel')
    expect(within(panel).getByText('succeeded')).toBeTruthy()
    expect(panel.textContent).toContain('Valid Hermex manifest: security-guidance v1.0.0')
    expect(panel.textContent).toContain('agent finished')
    expect(mockApi).toHaveBeenCalledWith(
      expect.objectContaining({
        path: '/api/market/deployments?profile=default',
        method: 'POST',
        body: expect.objectContaining({
          plugin: expect.objectContaining({ name: 'security-guidance', repo: ENTRY.repo, sha: SHA }),
          profile: 'default',
          model: 'model-b',
          reasoning: 'high'
        })
      })
    )

    const install = within(panel).getByRole('button', { name: 'Install' }) as HTMLButtonElement
    expect(install.disabled).toBe(false)
    fireEvent.click(install)
    expect(await within(panel).findByText('Installed and enabled security-guidance')).toBeTruthy()
    expect(mockApi).toHaveBeenCalledWith(
      expect.objectContaining({ path: '/api/market/deployments/dep-1/install?profile=default', method: 'POST' })
    )

    fireEvent.click(within(panel).getByRole('button', { name: 'Share' }))
    const share = await screen.findByTestId('market-share-result')
    expect(share.textContent).toContain('/tmp/market/shares/dep-1')
    expect(share.textContent).toContain('# Security Guidance')
  })

  it('serves the Plugins catalog from the market backend when the desktop bridge exists', async () => {
    vi.stubGlobal('hermesDesktop', { api: vi.fn() })
    const entries = await fetchCatalog('plugins')
    expect(entries).toHaveLength(1)
    expect(entries[0]).toMatchObject({
      name: 'security-guidance',
      repo: ENTRY.repo,
      sha: SHA,
      subdir: ENTRY.subdir,
      source: 'official',
      tools: ['security_tool'],
      hooks: ['pre_tool_call']
    })
    await expect(fetchCatalog('skills')).resolves.toEqual([])
    await waitFor(() =>
      expect(mockApi).toHaveBeenCalledWith(expect.objectContaining({ path: '/api/market/hermes/catalog' }))
    )
  })
})
