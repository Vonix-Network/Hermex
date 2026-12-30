import { useStore } from '@nanostores/react'
import { useEffect, useRef } from 'react'
import { useLocation } from 'react-router'

import { appViewForPath } from '@/app/routes'
import { syncAllProfileAvatarsFromGateway } from '@/store/portal-agent-avatar-sync'
import { $gatewayState } from '@/store/session'

/**
 * Keep recent chats and profile avatars current without requiring the user to open
 * a chat: refresh on returning to a chat route, on window focus / visibility, and
 * with a gentle visible poll. Cached rows stay on screen (the session refresh is
 * stale-while-revalidate). One refresh at a time per (connection, profile) scope so
 * a slow or hung remote can never accumulate overlapping requests, while switching
 * back to another machine still revalidates its list immediately. Callbacks are
 * read through a ref so listener effects do not rebind on every render.
 *
 * Shared by the classic ChatSidebar and the portal PortalSidebar so both desktop
 * shells get the same route-enter/focus/connection-switch behavior.
 */
export function useSidebarBackgroundRefresh(
  onRetrySessions: () => Promise<void> | void,
  connectionId: string | null | undefined,
  profile: string
): void {
  const { pathname } = useLocation()
  const gatewayState = useStore($gatewayState)
  const lastPathRef = useRef(pathname)
  const scopeKey = `${connectionId ?? ''}\u0000${profile}`
  const scopeRef = useRef(scopeKey)
  const lastScopeRef = useRef(scopeKey)
  scopeRef.current = scopeKey
  const retryRef = useRef(onRetrySessions)
  retryRef.current = onRetrySessions
  const inFlightScopeRef = useRef<string | null>(null)

  const refreshInBackground = () => {
    const scope = scopeRef.current

    if (inFlightScopeRef.current === scope) {
      return
    }

    inFlightScopeRef.current = scope
    void Promise.resolve()
      .then(() => retryRef.current?.())
      .catch(() => undefined)
      .finally(() => {
        if (inFlightScopeRef.current === scope) {
          inFlightScopeRef.current = null
        }
      })
    void syncAllProfileAvatarsFromGateway({ connectionId: connectionId ?? null, profile }).catch(() => undefined)
  }

  useEffect(() => {
    const previousPath = lastPathRef.current
    const previousScope = lastScopeRef.current
    const nextScope = scopeRef.current
    lastPathRef.current = pathname
    lastScopeRef.current = nextScope

    if (appViewForPath(pathname) !== 'chat') {
      return
    }

    // A machine or profile selection can move while the chat route stays put.
    // Path-only gating left the newly selected source painting its cached
    // snapshot (or an empty list) until the user opened or created a chat.
    if (previousPath === pathname && previousScope === nextScope) {
      return
    }

    refreshInBackground()
    // eslint-disable-next-line react-hooks/exhaustive-deps -- helper reads current refs
  }, [connectionId, profile, pathname])

  useEffect(() => {
    if (gatewayState !== 'open') {
      return
    }

    // A reconnect can land on the same route/scope; revalidate once it opens.
    refreshInBackground()

    let lastRefreshAt = 0

    const refreshVisible = () => {
      if (document.visibilityState === 'hidden') {
        return
      }

      const now = Date.now()

      if (now - lastRefreshAt < 1_500) {
        return
      }

      lastRefreshAt = now
      refreshInBackground()
    }

    window.addEventListener('focus', refreshVisible)
    document.addEventListener('visibilitychange', refreshVisible)
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible' && document.hasFocus()) {
        refreshVisible()
      }
    }, 15_000)

    return () => {
      window.clearInterval(timer)
      window.removeEventListener('focus', refreshVisible)
      document.removeEventListener('visibilitychange', refreshVisible)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- helper reads current refs
  }, [connectionId, gatewayState, profile])
}
