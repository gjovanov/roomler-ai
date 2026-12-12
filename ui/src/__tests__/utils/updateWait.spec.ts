// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { describe, expect, it } from 'vitest'
import {
  deadlineChoices,
  defaultDeadline,
  pushChip,
  pushFollowed,
  pushLine,
  sentPush,
  type SentPush,
} from '@/utils/updateWait'

describe('FR-156 P2a — the deadline the push dialogs offer', () => {
  it('offers now, 15 min by default, and at most 7 h', () => {
    const values = deadlineChoices(true).map((c) => c.value)
    expect(values).toContain(0)
    expect(values).toContain(900)
    expect(Math.max(...values)).toBe(7 * 3600)
    expect(values.every((v) => v >= 0 && v <= 7 * 3600)).toBe(true)
    expect(defaultDeadline(true)).toBe(900)
    expect(deadlineChoices(true).find((c) => c.value === 0)?.title).toMatch(/now/i)
    expect(deadlineChoices(true).find((c) => c.value === 900)?.title).toContain('15 min')
  })

  // K2a — green on the seam by design: before P2a no deadline was offered.
  it('K2a: offers no deadline while the server says its switch is off', () => {
    expect(deadlineChoices(false)).toEqual([])
    expect(defaultDeadline(false)).toBe(0)
  })
})

describe('FR-156 P2a (W14) — the bulk result lists each target\'s wait', () => {
  const delivered = { agent_id: 'a1', delivered: true, push_id: 'p1' }

  it('says how long a device that waits may wait, and that one that does not installs at once', () => {
    expect(pushLine({ ...delivered, waits: true, deadline_secs: 900 })).toContain('waits up to 15 min')
    expect(pushLine({ ...delivered, waits: true, deadline_secs: 7 * 3600 })).toContain('waits up to 7 h')
    expect(pushLine({ ...delivered, waits: true, deadline_secs: 0 })).toContain('installs now')
    expect(pushLine({ ...delivered, waits: false, deadline_secs: 900 })).toContain('installs at once')
  })

  it('says why a target got nothing: offline, or refused', () => {
    expect(pushLine({ agent_id: 'a2', delivered: false, waits: false })).toContain('offline')
    expect(
      pushLine({ agent_id: 'a3', delivered: false, waits: false, refused: 'x', refused_code: 'primary_org' }),
    ).toContain('another organization')
  })

  it('keeps a delivered target until a word names its push, and nothing of one that got none', () => {
    const kept = sentPush({ ...delivered, waits: true, deadline_secs: 900 }, 5_000)
    expect(kept).toEqual({ push_id: 'p1', waits: true, deadline_secs: 900, sent_at_ms: 5_000 })
    expect(sentPush({ agent_id: 'a2', delivered: false, waits: false }, 5_000)).toBeNull()
  })
})

describe('FR-156 P2a (W14) — a row reads "sent, no answer yet" until a word names its push', () => {
  const sent: SentPush = { push_id: 'p2', waits: true, deadline_secs: 900, sent_at_ms: 0 }
  const waiting = {
    push_id: 'p2',
    state: 'waiting',
    waits_for: ['1 remote-control session(s)', '1 SSH connection(s)'],
    until_unix: 1_796_000_900,
    version: '0.4.243',
  }

  it('before any word, and while the word answers another push, even a waiting one', () => {
    expect(pushChip(undefined, sent, 1_000)?.text).toBe('update sent, no answer yet')
    expect(pushChip({ ...waiting, push_id: 'p1' }, sent, 1_000)?.text).toBe('update sent, no answer yet')
  })

  it('never says waiting on the strength of `waits` alone', () => {
    expect(pushChip(undefined, sent, 1_000)?.text).not.toMatch(/wait(s|ing)\b/)
  })

  it('shows the word that names it: what it waits for, until when', () => {
    const chip = pushChip(waiting, sent, 1_000)
    expect(chip?.text).toContain('update waits')
    expect(chip?.color).toBe('warning')
    expect(chip?.tooltip).toContain('1 remote-control session(s)')
    expect(chip?.tooltip).toContain('1 SSH connection(s)')
    expect(pushChip({ push_id: 'p2', state: 'installing', version: '0.4.243' }, sent, 1_000)?.text).toContain(
      'installing 0.4.243',
    )
    expect(pushChip({ push_id: 'p2', state: 'done', version: '0.4.243' }, sent, 1_000)?.text).toContain('0.4.243')
    expect(pushChip({ push_id: 'p2', state: 'up_to_date', version: '0.4.243' }, sent, 1_000)?.text).toContain(
      'up to date',
    )
    expect(pushChip({ push_id: 'p2', state: 'dropped' }, sent, 1_000)?.text).toContain('dropped')
  })

  it('says a device that installs at once does so, and stops saying it once that is long past', () => {
    const atOnce = { ...sent, waits: false }
    expect(pushChip(undefined, atOnce, 1_000)?.text).toContain('installs at once')
    expect(pushChip(undefined, atOnce, 60 * 60_000)).toBeNull()
  })

  it('shows a word with no push from here only while it says something: a wait, an install, a dropped push', () => {
    expect(pushChip(waiting, null, 1_000)?.text).toContain('update waits')
    expect(pushChip({ push_id: 'p9', state: 'installing', version: '0.4.243' }, null, 1_000)).not.toBeNull()
    expect(pushChip({ push_id: 'p9', state: 'dropped' }, null, 1_000)).not.toBeNull()
    expect(pushChip({ push_id: 'p9', state: 'done', version: '0.4.243' }, null, 1_000)).toBeNull()
    expect(pushChip({ push_id: 'p9', state: 'up_to_date' }, null, 1_000)).toBeNull()
    expect(pushChip(undefined, null, 1_000)).toBeNull()
  })

  it('shows a state it does not know as the device\'s word, and only for its own push', () => {
    expect(pushChip({ push_id: 'p2', state: 'noticed' }, sent, 1_000)?.text).toContain('noticed')
    expect(pushChip({ push_id: 'p9', state: 'noticed' }, null, 1_000)).toBeNull()
  })
})

describe('FR-156 P2a — how long the page reads the rows again for a push it sent', () => {
  const sent: SentPush = { push_id: 'p2', waits: true, deadline_secs: 900, sent_at_ms: 0 }
  const past = (900 + 15 * 60) * 1000

  it('follows a device that waits until its word ends the push, or its deadline is well past', () => {
    expect(pushFollowed(undefined, sent, 1_000)).toBe(true)
    expect(pushFollowed({ push_id: 'p1', state: 'done' }, sent, 1_000)).toBe(true)
    expect(pushFollowed({ push_id: 'p2', state: 'waiting' }, sent, 1_000)).toBe(true)
    expect(pushFollowed({ push_id: 'p2', state: 'installing' }, sent, 1_000)).toBe(true)
    expect(pushFollowed({ push_id: 'p2', state: 'noticed' }, sent, 1_000)).toBe(true)
    for (const state of ['done', 'up_to_date', 'dropped']) {
      expect(pushFollowed({ push_id: 'p2', state }, sent, 1_000), state).toBe(false)
    }
    expect(pushFollowed(undefined, sent, past - 1)).toBe(true)
    expect(pushFollowed(undefined, sent, past + 1)).toBe(false)
  })

  it('follows a device that installs at once while its row says so, and nothing it did not send', () => {
    const atOnce = { ...sent, waits: false }
    expect(pushFollowed(undefined, atOnce, 1_000)).toBe(true)
    expect(pushFollowed(undefined, atOnce, 10 * 60_000)).toBe(false)
    expect(pushFollowed({ push_id: 'p2', state: 'waiting' }, null, 1_000)).toBe(false)
  })
})
