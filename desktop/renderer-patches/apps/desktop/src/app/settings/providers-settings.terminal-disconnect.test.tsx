import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { atom } from 'nanostores'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ConfirmHost } from '@/components/confirm-host'
import { $confirmRequest } from '@/store/confirm'
import type { OAuthProvider } from '@/types/hermes'

import { ProvidersSettings } from './providers-settings'

// The provider setup and removal flows are UI-first: a connected external
// provider is removed through the app's own API, never by running a shell
// command. This test pins that: the row offers no terminal affordance, and the
// removal goes through `disconnectOAuthProvider`.

const listOAuthProviders = vi.fn()
const disconnectOAuthProvider = vi.fn()
const startManualProviderOAuth = vi.fn()
const notify = vi.fn()
const notifyError = vi.fn()

vi.mock('@/hermes', () => ({
  setApiRequestProfile: vi.fn(),
  getProfiles: async () => ({ profiles: [] }),
  disconnectOAuthProvider: (...args: unknown[]) => disconnectOAuthProvider(...args),
  getEnvVars: async () => ({}),
  listOAuthProviders: (...args: unknown[]) => listOAuthProviders(...args)
}))

vi.mock('@/store/onboarding', () => ({
  $desktopOnboarding: atom({ manual: false }),
  startManualProviderOAuth: (...args: unknown[]) => startManualProviderOAuth(...args),
  startManualLocalEndpoint: vi.fn()
}))

vi.mock('@/store/notifications', () => ({
  notify: (notification: unknown) => notify(notification),
  notifyError: (...args: unknown[]) => notifyError(...args)
}))

function connectedExternal(patch: Partial<OAuthProvider> = {}): OAuthProvider {
  return {
    cli_command: 'external login',
    disconnectable: false,
    docs_url: '',
    flow: 'external',
    id: 'external-cli',
    name: 'External CLI',
    status: { logged_in: true },
    ...patch
  }
}

beforeEach(() => {
  listOAuthProviders.mockResolvedValue({ providers: [connectedExternal()] })
  disconnectOAuthProvider.mockResolvedValue({ ok: false, provider: 'external-cli' })
  Object.defineProperty(window, 'hermesDesktop', {
    configurable: true,
    value: { terminal: {} }
  })
})

afterEach(() => {
  cleanup()
  $confirmRequest.set(null)
  vi.clearAllMocks()
})

async function renderAccounts() {
  await act(async () => {
    render(
      <>
        <ProvidersSettings onClose={vi.fn()} onViewChange={vi.fn()} view="accounts" />
        <ConfirmHost />
      </>
    )
  })
}

describe('connected external provider row', () => {
  it('offers no terminal affordance and never runs a shell command', async () => {
    await renderAccounts()

    // The row is present...
    expect(await screen.findByText('External CLI')).toBeTruthy()
    // ...but nothing on it offers to run a removal command in a terminal.
    expect(screen.queryByRole('button', { name: /in terminal/i })).toBeNull()
    expect(screen.queryByText(/terminal/i)).toBeNull()
  })

  it('removes the account through the app API, not a shell command', async () => {
    listOAuthProviders.mockResolvedValue({
      providers: [
        {
          cli_command: 'hermex auth add nous',
          disconnectable: true,
          docs_url: '',
          flow: 'device_code',
          id: 'nous',
          name: 'Nous Portal',
          status: { logged_in: true }
        }
      ]
    })

    await renderAccounts()
    fireEvent.click(await screen.findByRole('button', { name: 'Remove Nous Portal' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Disconnect' }))

    await waitFor(() => expect(disconnectOAuthProvider).toHaveBeenCalled())
    expect(startManualProviderOAuth).not.toHaveBeenCalled()
    expect(notify).not.toHaveBeenCalledWith(expect.objectContaining({ kind: 'success' }))
    expect(notify).not.toHaveBeenCalledWith(expect.objectContaining({ title: 'Account removed' }))
    expect(notifyError).toHaveBeenCalled()
  })
})
