// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-156 P2a (W14) — the Devices page and an update push's deadline: both
// push dialogs offer the deadline when the server does, the result lists each
// target's wait, and each row shows the device's report of the push, in the
// table and on the cards. What each says is `utils/updateWait.ts`, tested on
// its own; AgentsSection is too large to mount, so its template is parsed and
// the wiring is locked, as fr120P4Devices.spec.ts does.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'

const source = readFileSync(resolve(process.cwd(), 'src/components/admin/AgentsSection.vue'), 'utf8')
const root = parseSfc(source, { filename: 'AgentsSection.vue' }).descriptor.template!.ast as unknown as ElementNode

function walk(node: ElementNode | TemplateChildNode, visit: (el: ElementNode) => void): void {
  if (!('children' in node) || !Array.isArray(node.children)) return
  if (node.type === NodeTypes.ELEMENT) visit(node)
  for (const c of node.children as TemplateChildNode[]) walk(c, visit)
}
/** A bound attribute's expression, a static one's value, or a directive's expression. */
function attr(el: ElementNode, name: string): string | null {
  for (const p of el.props) {
    if (p.type === NodeTypes.ATTRIBUTE && p.name === name) return p.value?.content ?? ''
    if (p.type === NodeTypes.DIRECTIVE) {
      const arg = p.arg && 'content' in p.arg ? p.arg.content : null
      const exp = p.exp && 'content' in p.exp ? p.exp.content : ''
      if (p.name === 'bind' && arg === name) return exp
      if (p.name === 'on' && `@${arg}` === name) return exp
      if (`v-${p.name}` === name) return exp
    }
  }
  return null
}
const all: ElementNode[] = []
walk(root, (el) => all.push(el))
const byTestId = (id: string) => all.filter((el) => attr(el, 'data-testid') === id)

describe('AgentsSection — an update push\'s deadline (FR-156 P2a, W14)', () => {
  it('offers the deadline in both push dialogs, only when the server does', () => {
    for (const id of ['update-deadline-one', 'update-deadline-all']) {
      const select = byTestId(id)
      expect(select, id).toHaveLength(1)
      expect(attr(select[0], 'v-if'), id).toBe('deadlineOffered')
      expect(attr(select[0], 'v-model'), id).toBe('updateDeadline')
      expect(attr(select[0], 'items'), id).toBe('pushDeadlineChoices')
    }
  })

  it('lists each target of a push in its result', () => {
    const list = byTestId('update-push-results')
    expect(list).toHaveLength(1)
    const items: ElementNode[] = []
    walk(list[0], (e) => {
      if (e.tag === 'li') items.push(e)
    })
    expect(items).toHaveLength(1)
    expect(attr(items[0], 'v-for')).toContain('updateResults')
  })

  it('shows each row\'s report of a push, in the table and on the cards', () => {
    const chips = byTestId('agent-push-chip')
    expect(chips).toHaveLength(2)
    for (const chip of chips) expect(attr(chip, 'v-if')).toContain('pushChipFor(agentFor(item)!)')
    expect(source).toMatch(/function cardHasChips[\s\S]*?pushChipFor\(a\)/)
  })

  it('opens a dialog for one device\'s push, rather than pushing on the click', () => {
    expect(source).toMatch(/case 'update': return openUpdate\(a\)/)
  })
})
