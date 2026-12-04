<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <v-card variant="outlined">
    <v-card-title class="d-flex align-center">
      <v-icon icon="mdi-clipboard-text-clock-outline" color="primary" class="mr-2" />
      <span>Command audit</span>
      <v-spacer />
      <v-btn
        icon="mdi-refresh"
        size="small"
        variant="text"
        :loading="loading"
        aria-label="Refresh"
        @click="load"
      />
    </v-card-title>

    <v-card-subtitle class="pb-2 text-wrap">
      Every remote command attempted on this organization's devices — including
      the ones that were refused. Retained for 90 days.
    </v-card-subtitle>

    <v-card-text>
      <v-alert v-if="error" type="error" variant="tonal" density="compact" class="mb-3">
        {{ error }}
      </v-alert>

      <div v-if="!loading && !entries.length" class="text-medium-emphasis text-caption">
        No commands have been attempted yet.
      </div>

      <!-- A card per entry below 600 px (table-stack-xs): the result and the
           command or detail sat about three screens to the right. 20 cards at
           a time (100 full cards were 43,398 px), and FR-120 P4: a card shows
           what decides (the device, when, the result, the command's first two
           lines) and opens on a tap for who, how and the whole command. Six
           labelled lines a card made the page 3.3× its desktop height. -->
      <template v-else>
        <v-table density="compact" class="table-stack-xs table-stack-xs--compact">
          <thead>
            <tr>
              <th>When</th>
              <th>Device</th>
              <th>Who</th>
              <th>Via</th>
              <th>Command</th>
              <th>Result</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="e in visible"
              :key="e.request_id"
              :class="{ 'stack-open': isOpen(e.request_id) }"
            >
              <td v-if="xs">
                <button
                  type="button"
                  class="stack-toggle"
                  :aria-expanded="isOpen(e.request_id)"
                  data-testid="audit-row-toggle"
                  @click="toggle(e.request_id)"
                >
                  <span class="stack-toggle__text">
                    <span class="font-weight-medium">{{ deviceName(e.agent_id) }}</span>
                    <span class="text-caption text-medium-emphasis"> · {{ fmtWhen(e.at) }}</span>
                  </span>
                  <v-chip size="x-small" :color="resultColor(e)" variant="flat" class="flex-shrink-0">
                    {{ resultLabel(e) }}
                  </v-chip>
                  <v-icon size="small" class="flex-shrink-0" aria-hidden="true">
                    {{ isOpen(e.request_id) ? 'mdi-chevron-up' : 'mdi-chevron-down' }}
                  </v-icon>
                </button>
              </td>
              <td v-if="!xs" data-label="When" class="text-no-wrap">{{ fmtWhen(e.at) }}</td>
              <td v-if="!xs" data-label="Device" class="text-no-wrap">{{ deviceName(e.agent_id) }}</td>
              <td data-label="Who" class="text-no-wrap stack-detail">{{ userName(e.user_id) }}</td>
              <td data-label="Via" class="stack-detail">
                <v-chip size="x-small" variant="tonal">{{ e.source }}</v-chip>
              </td>
              <td data-label="Command" class="stack-block">
                <code
                  class="audit-cmd"
                  :class="{ 'audit-cmd--open': isOpen(e.request_id) }"
                  :title="e.command"
                >{{ e.command }}</code>
              </td>
              <td v-if="!xs" data-label="Result" class="text-no-wrap">
                <v-chip size="x-small" :color="resultColor(e)" variant="flat">
                  {{ resultLabel(e) }}
                </v-chip>
                <v-chip
                  v-if="ranAsLabel(e)"
                  size="x-small"
                  variant="outlined"
                  class="ml-1"
                  :title="ranAsTitle(e)"
                >
                  {{ ranAsLabel(e) }}
                </v-chip>
              </td>
              <!-- The identity it ran as, or an ended call was sent to, spelled
                   out: on a desktop that is the chip's title, which a finger never reaches. -->
              <td v-if="xs && ranAsLabel(e)" :data-label="e.denied ? 'Sent as' : 'Ran as'" class="stack-detail">
                {{ ranAsTitle(e) }}
              </td>
            </tr>
          </tbody>
        </v-table>
        <div v-if="remaining" class="text-center mt-2">
          <v-btn variant="tonal" size="small" data-testid="audit-show-more" @click="showMore">
            Show {{ nextCount }} more
          </v-btn>
        </div>
      </template>
    </v-card-text>
  </v-card>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { useDisplay } from 'vuetify'
import { useAgentStore, type ExecAuditEntry } from '@/stores/agents'
import { deviceLabel } from '@/composables/useHideDeviceName'
import { useOpenRows } from '@/composables/useOpenRows'
import { usePhoneSlice } from '@/composables/usePhoneSlice'

const props = defineProps<{
  tenantId: string
  /** Narrow to one device's history; omit for the whole org. */
  agentId?: string
}>()

const agentStore = useAgentStore()
const entries = ref<ExecAuditEntry[]>([])
const loading = ref(false)
const error = ref<string | null>(null)

// FR-116 P3d — a phone shows 20 cards at a time. FR-120 P4 — each card shows
// what decides and opens on a tap for the rest, the whole command included
// (`title` is the desktop's way to the whole of it, and a touch screen has no
// hover).
const { xs } = useDisplay()
const { visible, remaining, nextCount, showMore } = usePhoneSlice(entries)
const { isOpen, toggle } = useOpenRows<string>()

/** Human wording for each refusal, so a reader learns WHICH gate said no.
 *  "Denied" alone would throw away the only useful part of the record. */
const DENY_LABEL: Record<string, string> = {
  org_disabled: 'org switched off',
  no_permission: 'no permission',
  device_disabled: 'device switched off',
  caller_not_allowed: 'caller not allowed',
  shell_not_allowed: 'shell not allowed',
  origin_not_allowed: 'origin not allowed',
  unsupported: 'roomlerd too old',
  offline: 'device offline',
  consent_denied: 'consent denied',
  rate_limited: 'rate limited',
  agent_disabled: 'disabled on device',
  system_required: 'SYSTEM required',
  claim_refused: 'claim refused',
  run_as_unavailable: 'needs the SYSTEM service',
}

/** FR-94 — the identity the server sent the command to. `worker` stays
 *  unlabelled on purpose: it is every device before FR-94 (root on Linux). */
const RAN_AS_LABEL: Record<string, string> = {
  system: 'SYSTEM',
  console_user: 'as user',
}

function ranAsLabel(e: ExecAuditEntry): string | null {
  return e.ran_as ? (RAN_AS_LABEL[e.ran_as] ?? null) : null
}

function ranAsTitle(e: ExecAuditEntry): string {
  const how = e.denied && e.ran_as ? 'Sent to run' : 'Ran' // FR-163: an ended call may not have run
  if (e.ran_as === 'system') return `${how} as SYSTEM through the device's service`
  return `${how} through the device's service as the signed-in user`
}

const deviceNames = computed(() => {
  const m: Record<string, string> = {}
  for (const a of agentStore.agents) m[a.id] = deviceLabel(a)
  return m
})

const userNames = computed(() => {
  const m: Record<string, string> = {}
  for (const u of agentStore.tenantMembers) m[u.user_id] = u.display_name || u.nickname || u.user_id
  return m
})

function deviceName(id: string): string {
  return deviceNames.value[id] ?? id.slice(0, 8)
}

function userName(id: string): string {
  // FR-94 — a refused claim names no user: the device's service asked.
  if (/^0{24}$/.test(id)) return "device's service"
  return userNames.value[id] ?? id.slice(0, 8)
}

function resultLabel(e: ExecAuditEntry): string {
  // FR-163 — a refusal that names an identity is a call that was sent to the
  // device and ended before its result: the command may have run.
  if (e.denied && e.ran_as) return `access ended (${DENY_LABEL[e.denied] ?? e.denied})`
  if (e.denied) return DENY_LABEL[e.denied] ?? e.denied
  if (e.exit_code === 0) return 'ok'
  return `exit ${e.exit_code ?? '?'}`
}

function resultColor(e: ExecAuditEntry): string {
  if (e.denied) return 'error'
  return e.exit_code === 0 ? 'success' : 'warning'
}

function fmtWhen(at: string): string {
  const d = new Date(at)
  return Number.isNaN(d.getTime()) ? at : d.toLocaleString()
}

// #4257 — only the latest load writes, and only while the org is still the
// one it asked for: a log or a refusal for the previous org that lands after
// a change of org is dropped.
let loadSeq = 0

async function load() {
  const mine = ++loadSeq
  const tenantId = props.tenantId
  const current = () => mine === loadSeq && tenantId === props.tenantId
  loading.value = true
  error.value = null
  try {
    const res = await agentStore.fetchExecAudit(tenantId, {
      agentId: props.agentId,
      perPage: 100,
    })
    if (current()) entries.value = res.items
  } catch (e) {
    if (current()) {
      error.value = (e as Error).message
      entries.value = []
    }
  } finally {
    if (current()) loading.value = false
  }
}

// #4257 — a routed section: a change of org in the URL reuses it with a new
// `tenantId`, so it follows its org from the start. A change empties the
// previous org's rows until this org's land.
watch(
  () => props.tenantId,
  (tenantId, previous) => {
    if (previous !== undefined) entries.value = []
    void load()
    // This org's people, not any: a list that holds another org's members is
    // not empty.
    void agentStore.ensureTenantMembers(tenantId)
  },
  { immediate: true },
)

defineExpose({ load })
</script>

<style scoped>
.audit-cmd {
  font-size: 0.75rem;
  /* Long one-liners are the norm here; clamp rather than let one row blow
     the table's width out. */
  display: inline-block;
  max-width: 42ch;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  vertical-align: bottom;
}
/* A phone stacks the row into a card (table-stack-xs), so the command has
   the card's whole width and nothing to blow out. It shows two lines until
   its card is opened (`title`, above, is the desktop's way in, and a touch
   screen has no hover). A script showed in full ran to 1,936 px in one
   card. */
@media (max-width: 599.98px) {
  .audit-cmd {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    max-width: 100%;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .audit-cmd--open {
    display: block;
    -webkit-line-clamp: unset;
    line-clamp: none;
  }
}
</style>
