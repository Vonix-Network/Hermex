/**
 * The Hermex animated update screen (Hermes parity).
 *
 * Upstream Hermes shows its update progress as an animated screen: the particle
 * `Loader`, a progress bar, and a row per updater stage the run has reached.
 * This is the same screen for Hermex, driven by the REAL updater's own state:
 *
 *   - the stage names come from the updater's progress stream (`prepare`,
 *     `fetch`, `update`, `restart`, `done`, `error`), not from a local timer;
 *   - the percent is the updater's own percent — `null` means the updater has no
 *     measurable progress for that step, and the bar then runs indeterminate;
 *   - a failure shows the updater's real error text, with a retry and a close.
 *
 * Nothing here fabricates progress: with no updater report, the screen shows an
 * indeterminate bar and the last real message, never a made-up percentage.
 */

import { type ReactElement, useEffect, useMemo, useState } from 'react'

import { Button } from '@/components/ui/button'
import { Codicon } from '@/components/ui/codicon'
import { ErrorState } from '@/components/ui/error-state'
import { Loader } from '@/components/ui/loader'
import { Progress } from '@/components/ui/progress'
import { useI18n } from '@/i18n'
import {
  failureMessage,
  isUpdateStage,
  normalizePercent,
  reachedStages,
  versionPair,
  type UpdateScreenProgress
} from '@/lib/update-progress'
import { cn } from '@/lib/utils'

export {
  failureMessage,
  isUpdateStage,
  normalizePercent,
  reachedStages,
  versionPair,
  type UpdateScreenProgress
}

export interface UpdateProgressScreenProps {
  /** The updater's milestones so far, oldest first. */
  progress: readonly UpdateScreenProgress[]
  /** Re-run the updater after a failure. */
  onRetry?: () => void
  /** Leave the screen. */
  onClose?: () => void
  /** True while the updater is still running. */
  running?: boolean
}

/**
 * The animated update screen: the loader, the bar, and one row per stage the
 * updater has reached, with the real message under each stage.
 */
export function UpdateProgressScreen({
  onClose,
  onRetry,
  progress,
  running = true
}: UpdateProgressScreenProps): ReactElement {
  const { t } = useI18n()
  const u = t.updates
  const stages = useMemo(() => reachedStages(progress), [progress])
  const error = useMemo(() => failureMessage(progress), [progress])
  const versions = useMemo(() => versionPair(progress), [progress])
  const last = progress[progress.length - 1]
  const percent = normalizePercent(last?.percent)
  const failed = error !== null

  // A finished run has no more progress to show: the bar sits at its last value.
  const currentStage = failed ? 'error' : last?.stage
  const label = currentStage && u.stages[currentStage] ? u.stages[currentStage] : u.updates.stages.idle
  const body = failed ? u.errorBody : u.applyingBody

  if (failed) {
    return (
      <ErrorState
        className="px-6 pb-6 pt-7 pr-8"
        description={
          <div className="max-w-prose text-center text-sm leading-5 text-muted-foreground">
            <p>{error}</p>
            <p className="mt-2">{u.errorBody}</p>
          </div>
        }
        title={<h2 className="text-center text-xl font-semibold tracking-tight">{u.errorTitle}</h2>}
      >
        <div className="flex flex-wrap items-center justify-end gap-2">
          {onClose && (
            <Button onClick={onClose} variant="text">
              {u.notNow}
            </Button>
          )}
          {onRetry && (
            <Button className="font-semibold" onClick={onRetry} size="lg">
              {u.tryAgain}
            </Button>
          )}
        </div>
      </ErrorState>
    )
  }

  const done = last?.stage === 'done'

  return (
    <div className="grid gap-5 px-6 pb-6 pt-7">
      <div className="flex flex-col items-center gap-3 text-center">
        {done ? (
          <Codicon aria-hidden className="size-16 text-primary" name="check" />
        ) : (
          <Loader className="size-16" label={label} type="lemniscate-bloom" />
        )}

        <h2 className="text-center text-xl">{done ? u.stages.done : label}</h2>
        <p className="text-center text-sm">{done ? u.allSetTitle : body}</p>

        {versions && (
          <p className="text-center text-xs text-muted-foreground">
            {versions.from} → {versions.to}
          </p>
        )}

        {last?.message.trim() && (
          <p className="max-w-lg break-words text-center text-xs leading-5 text-muted-foreground">
            {last.message.trim()}
          </p>
        )}
      </div>

      {stages.length > 0 && (
        <ul className="grid gap-2">
          {stages.map(({ message, stage }, index) => {
            const current = index === stages.length - 1

            return (
              <li className="flex items-center justify-between gap-3 text-sm" key={stage}>
                <span className="min-w-0">
                  <span className="font-medium">{u.stages[stage] ?? stage}</span>
                  {message.trim() && <span className="ml-2 text-muted-foreground">{message.trim()}</span>}
                </span>
                <Codicon
                  aria-hidden
                  className={cn('shrink-0', current ? 'text-primary' : 'text-muted-foreground')}
                  name={current && running ? 'loading' : 'check'}
                />
              </li>
            )
          })}
        </ul>
      )}

      <Progress
        aria-label={label}
        indeterminate={percent === null}
        size="lg"
        value={percent === null ? 0 : percent / 100}
      />

      {onClose && !running && (
        <Button className="font-semibold" onClick={onClose} size="lg" variant="secondary">
          {u.done}
        </Button>
      )}
    </div>
  )
}

/**
 * A small self-contained panel that runs the update and shows the animated
 * screen. It subscribes to the updater's progress stream and keeps only the
 * updater's own reports.
 */
export function useUpdateProgressStream(): {
  progress: UpdateScreenProgress[]
  clear: () => void
} {
  const [progress, setProgress] = useState<UpdateScreenProgress[]>([])

  useEffect(() => {
    const bridge = typeof window === 'undefined' ? undefined : window.hermesDesktop?.updates
    if (!bridge?.onProgress) {
      return
    }
    return bridge.onProgress(payload => {
      if (!payload || !isUpdateStage(payload.stage as unknown)) {
        return
      }
      const entry: UpdateScreenProgress = {
        stage: payload.stage,
        message: typeof payload.message === 'string' ? payload.message : '',
        percent: normalizePercent(payload.percent),
        at: typeof payload.at === 'number' ? payload.at : Date.now()
      }
      setProgress(current => [...current, entry])
    })
  }, [])

  return { clear: () => setProgress([]), progress }
}
