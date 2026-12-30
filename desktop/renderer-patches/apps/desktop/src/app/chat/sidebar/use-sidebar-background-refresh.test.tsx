// @vitest-environment jsdom
import { act, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { $gatewayState } from '@/store/session'

import { useSidebarBackgroundRefresh } from './use-sidebar-background-refresh'

vi.mock('@/store/portal-agent-avatar-sync', () => ({
  syncAllProfileAvatarsFromGateway: vi.fn(async () => undefined)
}))

function Harness({
  connectionId,
  profile,
  onRetry
}: {
  connectionId: string | null | undefined
  profile: string
  onRetry: () => Promise<void>
}) {
  useSidebarBackgroundRefresh(onRetry, connectionId, profile)

  return null
}

afterEach(() => {
  $gatewayState.set('idle')
})

describe('useSidebarBackgroundRefresh', () => {
  it('revalidates the new machine immediately when the connection changes on the same chat route', async () => {
    $gatewayState.set('open')
    const retry = vi.fn(async () => undefined)
    const { rerender } = render(
      <MemoryRouter initialEntries={['/chat']}>
        <Harness connectionId="local" onRetry={retry} profile="default" />
      </MemoryRouter>
    )

    await act(async () => {
      await Promise.resolve()
    })
    expect(retry).toHaveBeenCalledTimes(1)
    retry.mockClear()

    rerender(
      <MemoryRouter initialEntries={['/chat']}>
        <Harness connectionId="laptop" onRetry={retry} profile="default" />
      </MemoryRouter>
    )

    await act(async () => {
      await Promise.resolve()
    })
    expect(retry).toHaveBeenCalledTimes(1)

    retry.mockClear()
    rerender(
      <MemoryRouter initialEntries={['/chat']}>
        <Harness connectionId="laptop" onRetry={retry} profile="default" />
      </MemoryRouter>
    )
    await act(async () => {
      await Promise.resolve()
    })
    expect(retry).not.toHaveBeenCalled()
  })

  it('revalidates when the profile changes on the same machine and route', async () => {
    $gatewayState.set('open')
    const retry = vi.fn(async () => undefined)
    const { rerender } = render(
      <MemoryRouter initialEntries={['/chat']}>
        <Harness connectionId="laptop" onRetry={retry} profile="default" />
      </MemoryRouter>
    )
    await act(async () => {
      await Promise.resolve()
    })
    retry.mockClear()

    rerender(
      <MemoryRouter initialEntries={['/chat']}>
        <Harness connectionId="laptop" onRetry={retry} profile="research" />
      </MemoryRouter>
    )
    await act(async () => {
      await Promise.resolve()
    })
    expect(retry).toHaveBeenCalledTimes(1)
  })
})
