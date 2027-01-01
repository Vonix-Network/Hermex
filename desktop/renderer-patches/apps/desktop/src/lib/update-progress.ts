/**
 * The Hermex animated update screen's pure logic.
 *
 * Kept free of React and DOM so the contract — which stages the screen shows,
 * when it shows a percent, which version pair it reads, and which failure text
 * it shows — is unit-testable on its own.
 *
 * Everything here comes from the REAL updater's reports: the stage names are the
 * updater's own, the percent is the updater's own (null when it has no
 * measurable progress), and the failure text is the updater's own error.
 */

/** The updater's stage names, as the desktop's update-stage vocabulary. */
export type UpdateScreenStage = 'prepare' | 'fetch' | 'update' | 'restart' | 'done' | 'error'

/** One updater milestone: the updater's own stage, message and percent. */
export interface UpdateScreenProgress {
  stage: UpdateScreenStage
  message: string
  percent: number | null
  at: number
}

/** The progress steps the screen shows, in the order the updater reaches them. */
export const UPDATE_STAGE_ORDER: readonly UpdateScreenStage[] = ['prepare', 'fetch', 'update', 'restart', 'done']

/** Every stage value the update stream may carry: the progress steps plus the failure stage. */
export const UPDATE_STAGE_VALUES: readonly UpdateScreenStage[] = [...UPDATE_STAGE_ORDER, 'error']

/** Whether a stage name is one the screen knows how to render. */
export function isUpdateStage(value: unknown): value is UpdateScreenStage {
  return typeof value === 'string' && (UPDATE_STAGE_VALUES as readonly string[]).includes(value)
}

/**
 * The percent the bar shows, or null when the updater has none.
 *
 * A percent outside 0-100 is clamped; a non-number is treated as "no percent"
 * so an unexpected report can never become a wrong number on screen.
 */
export function normalizePercent(value: unknown): number | null {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    return null
  }
  return Math.max(0, Math.min(100, Math.round(value)))
}

/**
 * The stages this run has reached, in order, each with its newest message.
 *
 * A repeated stage keeps the newest message, and the stages stay in the
 * updater's own order — the screen never invents a stage the updater did not
 * report.
 */
export function reachedStages(progress: readonly UpdateScreenProgress[]): {
  stage: UpdateScreenStage
  message: string
}[] {
  const reached = new Map<UpdateScreenStage, string>()

  for (const entry of progress) {
    if (!isUpdateStage(entry.stage)) {
      continue
    }
    reached.set(entry.stage, entry.message)
  }

  return [...reached].map(([stage, message]) => ({ stage, message }))
}

/**
 * The version the run started from and the version it reached.
 *
 * The updater's own "Hermex upgraded: a → b" line carries both; the screen
 * shows them as the from → to pair, never a version it made up.
 */
export function versionPair(progress: readonly UpdateScreenProgress[]): { from: string; to: string } | null {
  for (let index = progress.length - 1; index >= 0; index -= 1) {
    const message = progress[index].message
    const arrow = message.indexOf('→')
    if (arrow < 0) {
      continue
    }
    const from = message.slice(0, arrow).trim()
    const to = message.slice(arrow + 1).trim()
    const start = from.lastIndexOf(' ')
    const fromVersion = start >= 0 ? from.slice(start + 1).trim() : from
    if (fromVersion && to) {
      return { from: fromVersion, to }
    }
  }
  return null
}

/** The updater's real error text, if the run failed. */
export function failureMessage(progress: readonly UpdateScreenProgress[]): string | null {
  for (let index = progress.length - 1; index >= 0; index -= 1) {
    const entry = progress[index]
    if (entry.stage === 'error' && entry.message.trim()) {
      return entry.message.trim()
    }
  }
  return null
}
