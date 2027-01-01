import { describe, expect, it } from 'vitest'

import {
  failureMessage,
  isUpdateStage,
  normalizePercent,
  reachedStages,
  versionPair,
  type UpdateScreenProgress
} from './update-progress'

function progress(
  stage: UpdateScreenProgress['stage'],
  message: string,
  percent: number | null = null
): UpdateScreenProgress {
  return { stage, message, percent, at: 0 }
}

describe('update screen progress', () => {
  it('accepts only the updater stages it knows', () => {
    expect(isUpdateStage('prepare')).toBe(true)
    expect(isUpdateStage('fetch')).toBe(true)
    expect(isUpdateStage('update')).toBe(true)
    expect(isUpdateStage('restart')).toBe(true)
    expect(isUpdateStage('done')).toBe(true)
    expect(isUpdateStage('error')).toBe(true)
    expect(isUpdateStage('nonsense')).toBe(false)
    expect(isUpdateStage(undefined)).toBe(false)
    expect(isUpdateStage(7)).toBe(false)
  })

  it('never turns a missing percent into a number', () => {
    // The updater reports no percent for steps it cannot measure: the screen then runs an
    // indeterminate bar instead of inventing one.
    expect(normalizePercent(null)).toBeNull()
    expect(normalizePercent(undefined)).toBeNull()
    expect(normalizePercent(Number.NaN)).toBeNull()
    expect(normalizePercent('50')).toBeNull()
    expect(normalizePercent(0)).toBe(0)
    expect(normalizePercent(60)).toBe(60)
    expect(normalizePercent(100)).toBe(100)
    // An out-of-range report is clamped, never shown as-is.
    expect(normalizePercent(140)).toBe(100)
    expect(normalizePercent(-5)).toBe(0)
  })

  it('shows one row per stage the updater reached, keeping the newest message', () => {
    const stages = reachedStages([
      progress('prepare', 'Querying release metadata (3 attempts)...'),
      progress('fetch', 'starting download'),
      progress('fetch', 'archive downloaded, SHA-256 matched', 60),
      progress('update', 'v1.1.2-p4-rs verified before swap', 80)
    ])

    expect(stages.map(entry => entry.stage)).toEqual(['prepare', 'fetch', 'update'])
    expect(stages[1].message).toBe('archive downloaded, SHA-256 matched')
  })

  it('ignores a stage the updater never reported', () => {
    const stages = reachedStages([
      progress('prepare', 'starting'),
      { stage: 'bogus' as never, message: 'nope', percent: null, at: 0 }
    ])

    expect(stages.map(entry => entry.stage)).toEqual(['prepare'])
  })

  it('reads the version pair from the updater own upgrade line', () => {
    const pair = versionPair([
      progress('prepare', 'Querying release metadata (3 attempts)...'),
      progress('done', 'Hermex upgraded: 1.1.2-p3-rs → 1.1.2-p4-rs', 100)
    ])

    expect(pair).toEqual({ from: '1.1.2-p3-rs', to: '1.1.2-p4-rs' })
  })

  it('has no version pair when the updater reported no upgrade', () => {
    expect(versionPair([progress('prepare', 'Querying release metadata...')])).toBeNull()
    expect(versionPair([])).toBeNull()
  })

  it('surfaces the real failure text', () => {
    expect(
      failureMessage([
        progress('prepare', 'starting'),
        progress('error', 'staged binary failed `--version`; nothing was swapped')
      ])
    ).toBe('staged binary failed `--version`; nothing was swapped')

    // A run that has not failed has no failure text.
    expect(failureMessage([progress('prepare', 'starting')])).toBeNull()
    // An error stage with no text is not a failure message.
    expect(failureMessage([progress('error', '   ')])).toBeNull()
  })

  it('keeps a streamed error stage in the reached list so the failure can reach the screen', () => {
    const stages = reachedStages([
      progress('prepare', 'starting'),
      progress('error', 'staged binary failed `--version`; nothing was swapped')
    ])

    expect(stages).toEqual([
      { stage: 'prepare', message: 'starting' },
      { stage: 'error', message: 'staged binary failed `--version`; nothing was swapped' }
    ])
  })
})
