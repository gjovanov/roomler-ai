<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <v-card>
    <!-- No title text: the hosting view's h1 already says "Devices"
         (consistent with /rooms and /analytics) — the bar holds actions only. -->
    <v-card-title class="d-flex align-center">
      <v-spacer />
      <v-btn
        prepend-icon="mdi-update"
        variant="tonal"
        size="small"
        class="mr-2 d-none d-sm-inline-flex"
        :disabled="agentStore.agents.length === 0"
        @click="openUpdateAll"
      >
        Update all
      </v-btn>
      <!-- The phone fallback (docs/ui.md: a toolbar item hidden below sm
           keeps a way in): the same action, icon-only. -->
      <v-btn
        icon="mdi-update"
        variant="tonal"
        size="small"
        density="comfortable"
        class="mr-2 d-sm-none"
        :disabled="agentStore.agents.length === 0"
        aria-label="Update all"
        title="Update all"
        @click="openUpdateAll"
      />
      <!-- ONE enroll entry point for both kinds, at every width. -->
      <v-menu>
        <template #activator="{ props: menuProps }">
          <v-btn
            v-bind="menuProps"
            data-tour="enroll-button"
            prepend-icon="mdi-key-plus"
            append-icon="mdi-menu-down"
            color="primary"
            variant="flat"
            size="small"
          >
            Enroll
          </v-btn>
        </template>
        <v-list density="compact">
          <v-list-item prepend-icon="mdi-monitor" title="Device (remote desktop + mesh)" @click="openEnrollDialog" />
          <v-list-item prepend-icon="mdi-lan-pending" title="Tunnel client (CLI-only)" @click="openTunnelEnrollDialog" />
        </v-list>
      </v-menu>
    </v-card-title>

    <v-card-text>
      <v-alert
        v-if="agentStore.error"
        type="error"
        variant="tonal"
        closable
        @click:close="agentStore.error = null"
        class="mb-4"
      >
        {{ agentStore.error }}
      </v-alert>

      <!-- S1a — forced-update feedback (delivered / offline counts). -->
      <v-alert
        v-if="updateNotice"
        type="info"
        variant="tonal"
        closable
        @click:close="updateNotice = null"
        class="mb-4"
      >
        {{ updateNotice }}
      </v-alert>

      <!-- FR-156 P2a — the last update push's result, a line per target: how
           long it may wait for its live work, that it installs at once, that
           it is offline, or why it was not pushed. -->
      <v-alert
        v-if="updateResults.length > 0"
        type="info"
        variant="tonal"
        closable
        @click:close="updateResults = []"
        class="mb-4"
      >
        {{ pushSummary }}
        <ul class="ml-4 mt-1 push-results" data-testid="update-push-results">
          <li v-for="r in updateResults" :key="r.agent_id">
            <strong>{{ pushTargetName(r.agent_id) }}</strong>: {{ pushLine(r) }}
          </li>
        </ul>
      </v-alert>

      <!-- ONE toolbar for the grid and the cards: the same search, the same
           kind filter and the same count at every width. Phones used to get
           none of it (an unsearchable list of every device, then a separate
           tunnel-clients table). -->
      <div class="d-flex align-center mb-2 flex-wrap" :class="{ 'ga-2': mobile }">
        <v-text-field
          v-model="gridSearch"
          data-tour="device-search"
          density="compact"
          variant="outlined"
          hide-details
          clearable
          prepend-inner-icon="mdi-magnify"
          placeholder="Search name, tag, IP, MagicDNS…"
          :class="mobile ? 'device-search--full' : undefined"
          :style="mobile ? undefined : 'max-width: 340px'"
          aria-label="Search devices"
        />
        <!-- Kind filter. Default = devices WITHOUT tunnel clients — the
             remote-desktop fleet is what this page is about day-to-day;
             tunnels are one radio away. Server-side (`kind` param). -->
        <v-radio-group
          v-model="gridKind"
          inline
          hide-details
          density="compact"
          :class="mobile ? 'flex-grow-0' : 'ml-4 flex-grow-0'"
          aria-label="Filter by device kind"
        >
          <v-radio label="Devices" value="agent" density="compact" />
          <v-radio label="Tunnels" value="tunnel_client" density="compact" />
          <v-radio label="Both" value="both" density="compact" />
        </v-radio-group>
        <v-spacer />
        <span class="text-caption text-medium-emphasis mr-2">
          {{ deviceStore.total }}
          {{ gridKind === 'tunnel_client' ? (deviceStore.total === 1 ? 'tunnel' : 'tunnels') : deviceStore.total === 1 ? 'device' : 'devices' }}
        </span>
        <!-- Columns are a grid concept; the cards have none. -->
        <v-btn
          v-if="!mobile"
          icon="mdi-cog-outline"
          size="small"
          variant="text"
          :color="colsCustomized ? 'primary' : undefined"
          title="Configure columns"
          aria-label="Configure columns"
          @click="colDialogOpen = true"
        />
      </div>

      <!-- Desktop / landscape tablet (≥ md): the UNIFIED server-driven grid —
           agents + tunnel clients in ONE v-data-table-server. Search / sort /
           pagination run on the SERVER (GET /tenant/{tid}/device — q matches
           across the overlay join incl. IP + MagicDNS), and column
           visibility/order are per-user (useGridColumns → localStorage).
           The grid rows are the lean DeviceRow feed; rich agent-only cells
           (consent, codecs, the action menu) look the full Agent up from
           agentStore by id. Action column stays LEFTMOST so it never falls
           off the right edge (field bug 2026-05-01). Below md the SAME rows
           render as cards further down. -->
      <template v-if="!mobile">
        <v-data-table-server
          data-tour="device-grid"
          v-model:page="gridPage"
          v-model:items-per-page="gridPerPage"
          :headers="effectiveHeaders"
          :items="deviceStore.items"
          :items-length="deviceStore.total"
          :loading="deviceStore.loading"
          :items-per-page-options="[10, 25, 50, 100]"
          density="compact"
          class="agents-table"
          item-value="id"
          @update:options="onGridOptions"
        >
          <template #item.actions="{ item }">
            <div class="agents-actions-col d-flex align-center">
              <v-btn
                v-if="item.kind === 'agent'"
                icon="mdi-remote-desktop"
                size="small"
                variant="text"
                color="primary"
                :disabled="!item.is_online"
                :to="{ name: 'agent-remote', params: { tenantId, agentId: item.id } }"
                :aria-label="`Connect to ${deviceLabel(item)}`"
              />
              <DeviceActionsMenu
                :tenant-id="tenantId"
                :row="item"
                :agent="agentFor(item)"
                :client="clientFor(item)"
                :node="nodeFor(item)"
                :network-mounted="caps.has('network')"
                :may-read-diagnostics="mayReadDiagnostics"
                :update-busy="updateBusy === item.id"
                :rotate-key-busy="rotateKeyBusy === item.id"
                :update-blocked="updateBlockedText(agentFor(item))"
                @action="(a: DeviceAction) => onDeviceAction(item, a)"
              />
            </div>
          </template>
          <template #item.name="{ item }">
            <div class="d-flex align-center">
              <v-icon
                :color="rowPresenceColor(item)"
                size="small"
                class="mr-2"
                :title="rowPresenceTitle(item)"
              >
                {{ rowPresenceIcon(item) }}
              </v-icon>
              <span class="font-weight-medium">{{ deviceLabel(item) }}</span>
              <!-- FR-51 — the vanishing must never be a surprise: this device
                   removes itself (reaped after silence; immediately on a clean
                   stop), and a later enrollment is a NEW device. -->
              <FactChip
                v-if="item.ephemeral"
                size="x-small"
                color="warning"
                variant="tonal"
                class="ml-2"
                prepend-icon="mdi-clock-fast"
                explain="Ephemeral device — removes itself after inactivity or on clean shutdown; removal is final"
              >
                ephemeral
              </FactChip>
              <v-btn
                :icon="copiedAgentId === item.id ? 'mdi-check' : 'mdi-content-copy'"
                size="x-small"
                variant="text"
                :color="copiedAgentId === item.id ? 'success' : undefined"
                class="ml-1"
                @click="copyAgentId(item.id)"
                :aria-label="`Copy device ID for ${deviceLabel(item)}`"
                :title="copiedAgentId === item.id ? 'Copied!' : 'Copy device ID'"
              />
            </div>
            <div class="text-caption text-medium-emphasis d-flex align-center flex-nowrap">
              <!-- The machine-reported title collapses away by default once a
                   display name is set (column-picker checkbox; the remote
                   page reads the same preference). -->
              <span v-if="secondaryDeviceName(item, hideNameWhenDisplay)" class="mr-1">{{ item.name }} ·</span>
              <span class="agent-id-preview" :title="`Device ID: ${item.id}`">
                id: {{ shortId(item.id) }}
              </span>
              <span class="mx-1">·</span>
              <span :title="`machine_id: ${item.machine_id}`">{{ shortId(item.machine_id) }}</span>
              <span :title="versionTitle(item)"> · {{ versionLabel(item.version) }}</span>
              <!-- FR-27 — the companion's own version, and only when it
                   DISAGREES with the daemon's. Shown at all because the two
                   update by different mechanisms on every platform, so
                   "Update all" moving the daemon says nothing about the
                   desktop; hidden when they match because a second identical
                   number on every row is noise, and the whole point of the
                   field is the disagreement. -->
              <span
                v-if="companionSkew(item)"
                class="companion-skew ml-1"
                :title="`roomler-desktop is on v${companionSkew(item)} while the daemon is on v${item.version} — the companion updates separately (its own .deb on Linux, the .pkg on macOS, a daemon-side swap on Windows)`"
              >
                · desktop v{{ companionSkew(item) }}
              </span>
              <!-- FR-100 P1a — the device's own key, as a person reads it, so
                   what a browser pins can be checked against this list. Absent
                   until the device sends one. -->
              <span
                v-if="item.kind === 'agent' && agentFor(item)?.peer_auth_fingerprint"
                class="ml-1 text-mono"
                :title="`Device key fingerprint: ${agentFor(item)!.peer_auth_fingerprint}`"
              >
                · key {{ agentFor(item)!.peer_auth_fingerprint!.slice(0, 9) }}…
              </span>
            </div>
          </template>
          <template #item.kind="{ item }">
            <v-chip size="x-small" variant="tonal" :color="item.kind === 'agent' ? 'primary' : 'secondary'">
              {{ item.kind === 'agent' ? 'device' : 'tunnel' }}
            </v-chip>
          </template>
          <template #item.status="{ item }">
            <!-- FR-120 P1 — each chip's meaning opens on a tap (FactChip): a
                 `title` reaches a mouse only, and a touch tablet gets this grid. -->
            <FactChip
              size="small"
              :color="rowStatusColor(item)"
              variant="flat"
              :explain="rowPresenceTitle(item)"
            >
              {{ rowStatusLabel(item) }}
            </FactChip>
            <!-- FR-103 — only when the device's credential needs someone. -->
            <FactChip
              v-if="item.kind === 'agent' && agentFor(item) && credentialChip(agentFor(item)!.token_expires_at)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              prepend-icon="mdi-key-alert"
              :color="credentialChip(agentFor(item)!.token_expires_at)!.color"
              :explain="credentialChip(agentFor(item)!.token_expires_at)!.tooltip"
            >
              {{ credentialChip(agentFor(item)!.token_expires_at)!.text }}
            </FactChip>
            <!-- FR-106 — only when an online device has not installed a
                 release that has been out for a day. -->
            <FactChip
              v-if="item.kind === 'agent' && agentFor(item) && stallChip(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              prepend-icon="mdi-update"
              :color="stallChip(agentFor(item)!)!.color"
              :explain="stallChip(agentFor(item)!)!.tooltip"
              data-testid="agent-update-stall-chip"
            >
              {{ stallChip(agentFor(item)!)!.text }}
            </FactChip>
            <!-- FR-67 P5 — only when the last install needs a look: at work,
                 never reported, or a verdict short of verified. -->
            <FactChip
              v-if="item.kind === 'agent' && agentFor(item) && installChipFor(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              prepend-icon="mdi-package-down"
              :color="installChipFor(agentFor(item)!)!.color"
              :explain="installChipFor(agentFor(item)!)!.tooltip"
              data-testid="agent-install-chip"
            >
              {{ installChipFor(agentFor(item)!)!.text }}
            </FactChip>
            <!-- FR-156 P2a — an update push: sent and not answered yet, or
                 the device's own word for it (waits, installing, dropped). -->
            <FactChip
              v-if="item.kind === 'agent' && agentFor(item) && pushChipFor(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              prepend-icon="mdi-timer-sand"
              :color="pushChipFor(agentFor(item)!)!.color"
              :explain="pushChipFor(agentFor(item)!)!.tooltip"
              data-testid="agent-push-chip"
            >
              {{ pushChipFor(agentFor(item)!)!.text }}
            </FactChip>
            <!-- #3332 — only while the host crashes or its crash ladder has
                 tripped. Its tap opens the crash reports, which say what it
                 means, so it stays a plain chip (FactChip's rule). -->
            <v-chip
              v-if="item.kind === 'agent' && agentFor(item) && crashChipFor(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              prepend-icon="mdi-alert-octagon-outline"
              :color="crashChipFor(agentFor(item)!)!.color"
              :title="crashChipFor(agentFor(item)!)!.tooltip"
              data-testid="agent-crash-chip"
              @click="openCrashes(agentFor(item)!)"
            >
              {{ crashChipFor(agentFor(item)!)!.text }}
            </v-chip>
            <v-chip
              v-if="item.kind === 'agent' && agentFor(item) && remoteConfigChip(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              :color="remoteConfigChip(agentFor(item)!)!.color"
              :prepend-icon="remoteConfigChip(agentFor(item)!)!.icon"
              :title="remoteConfigChip(agentFor(item)!)!.tooltip"
              @click="openRemoteConfig(agentFor(item)!)"
            >
              {{ remoteConfigChip(agentFor(item)!)!.text }}
            </v-chip>
            <FactChip
              v-if="item.kind === 'agent' && agentFor(item) && keyRotationChip(agentFor(item)!)"
              size="x-small"
              variant="tonal"
              class="mt-1"
              :color="keyRotationChip(agentFor(item)!)!.color"
              :prepend-icon="keyRotationChip(agentFor(item)!)!.icon"
              :explain="keyRotationChip(agentFor(item)!)!.tooltip"
            >
              {{ keyRotationChip(agentFor(item)!)!.text }}
            </FactChip>
          </template>
          <template #item.os="{ item }">
            <v-chip size="x-small" :prepend-icon="osIcon(item.os as any)" variant="tonal">
              {{ item.os }}
            </v-chip>
          </template>
          <template #item.overlay_ip="{ item }">
            <template v-if="item.overlay_ip">
              <div class="text-caption text-mono">{{ item.overlay_ip }}</div>
              <div
                class="text-caption text-medium-emphasis text-mono"
                :title="deriveOverlayV6(item.overlay_ip) ?? undefined"
              >
                {{ deriveOverlayV6(item.overlay_ip) }}
              </div>
              <!-- FR-40 — the node's public key, so a rotation is visible as a
                   changed key rather than trusted from a chip. -->
              <div
                v-if="item.overlay_public_key"
                class="text-caption text-medium-emphasis text-mono"
                :title="`Overlay public key, epoch ${item.overlay_key_epoch ?? 0}: ${item.overlay_public_key}`"
              >
                key {{ item.overlay_public_key.slice(0, 10) }}… · e{{ item.overlay_key_epoch ?? 0 }}
              </div>
            </template>
            <span v-else class="text-caption text-medium-emphasis">—</span>
          </template>
          <template #item.magic_dns="{ item }">
            <div v-if="item.magic_dns_fqdn" class="d-flex align-center">
              <span class="text-caption text-mono">{{ item.magic_dns_fqdn }}</span>
              <v-btn
                :icon="copiedAgentId === item.magic_dns_fqdn ? 'mdi-check' : 'mdi-content-copy'"
                size="x-small"
                variant="text"
                class="ml-1"
                @click="copyAgentId(item.magic_dns_fqdn!)"
                :aria-label="`Copy MagicDNS name for ${deviceLabel(item)}`"
              />
            </div>
            <span v-else-if="item.magic_dns_name" class="text-caption text-mono" title="Tenant has no MagicDNS domain configured — bare overlay label">
              {{ item.magic_dns_name }}
            </span>
            <span v-else class="text-caption text-medium-emphasis">—</span>
          </template>
          <template #item.tags="{ item }">
            <div v-if="item.tags?.length" class="d-flex flex-nowrap ga-1">
              <v-chip v-for="t in item.tags.slice(0, 3)" :key="t" size="x-small" variant="tonal">
                {{ t }}
              </v-chip>
              <FactChip
                v-if="item.tags.length > 3"
                size="x-small"
                variant="tonal"
                :explain="item.tags.slice(3).join(', ')"
              >
                +{{ item.tags.length - 3 }}
              </FactChip>
            </div>
            <span v-else class="text-caption text-medium-emphasis">—</span>
          </template>
          <template #item.consent="{ item }">
            <!-- FR-116 D1 — the six access controls on demand, as on a phone:
                 the row shows the policy's summary (the card's Access line)
                 and the chevron opens the controls in place. Every control
                 open kept each row ~210 px tall. -->
            <template v-if="item.kind === 'agent' && agentFor(item)">
              <button
                type="button"
                class="consent-toggle"
                :aria-expanded="consentOpen.has(item.id)"
                :data-testid="`consent-toggle-${item.id}`"
                @click="toggleConsent(item.id)"
              >
                <span class="text-body-2">{{ consentSummary(agentFor(item)!) }}</span>
                <v-icon size="small">{{ consentOpen.has(item.id) ? 'mdi-chevron-up' : 'mdi-chevron-down' }}</v-icon>
              </button>
              <DeviceAccessPolicyFields
                v-if="consentOpen.has(item.id)"
                class="mt-1"
                :agent="agentFor(item)!"
                :busy="consentBusy === item.id"
                :owned-by-me="isOwnedByMe(agentFor(item)!)"
                variant="plain"
                @consent="(m: ConsentMode) => onConsentModeChange(agentFor(item)!, m)"
                @prompt-owner="(v: boolean) => onPromptOwnerChange(agentFor(item)!, v)"
                @input-mode="(m: 'free' | 'exclusive') => onInputModeChange(agentFor(item)!, m)"
                @idle-minutes="(m: number) => onIdleMinutesChange(agentFor(item)!, m)"
                @lock-on-end="(l: LockOnEnd) => onLockOnEndChange(agentFor(item)!, l)"
                @rc-overlay="(m: RcOverlayMode) => onRcOverlayChange(agentFor(item)!, m)"
              />
            </template>
            <span v-else class="text-caption text-medium-emphasis">—</span>
          </template>
          <template #item.codecs="{ item }">
            <template v-if="item.kind === 'agent' && agentFor(item)">
              <div v-if="codecChips(agentFor(item)!).length === 0" class="text-caption text-medium-emphasis">—</div>
              <div v-else-if="lgAndDown" class="d-flex flex-nowrap ga-1 align-center">
                <FactChip
                  size="x-small"
                  :color="codecChips(agentFor(item)!)[0].color"
                  variant="tonal"
                  :explain="codecChips(agentFor(item)!).map(c => c.tooltip).join(', ')"
                >
                  {{ codecChips(agentFor(item)!)[0].label }}
                </FactChip>
                <FactChip
                  v-if="codecChips(agentFor(item)!).length > 1"
                  size="x-small"
                  variant="tonal"
                  :explain="codecChips(agentFor(item)!).slice(1).map(c => c.tooltip).join(', ')"
                >
                  +{{ codecChips(agentFor(item)!).length - 1 }}
                </FactChip>
              </div>
              <div v-else class="d-flex flex-nowrap ga-1">
                <FactChip
                  v-for="codec in codecChips(agentFor(item)!)"
                  :key="codec.label"
                  size="x-small"
                  :color="codec.color"
                  variant="tonal"
                  :explain="codec.tooltip"
                >
                  {{ codec.label }}
                </FactChip>
              </div>
              <!-- A device the OS has muzzled looks identical to a healthy one
                   until you connect and get a black screen, because macOS
                   reports success either way. Say it here instead. -->
              <div v-if="permissionWarnings(agentFor(item)!).length" class="d-flex flex-nowrap ga-1 mt-1">
                <FactChip
                  v-for="w in permissionWarnings(agentFor(item)!)"
                  :key="w.label"
                  size="x-small"
                  color="warning"
                  variant="tonal"
                  :explain="w.tooltip"
                >
                  {{ w.label }}
                </FactChip>
              </div>
            </template>
            <span v-else class="text-caption text-medium-emphasis">—</span>
          </template>
          <template #item.last_seen_at="{ item }">
            <span class="text-caption" :title="fmtDate(item.last_seen_at)">{{ fmtRelative(item.last_seen_at) }}</span>
          </template>
          <template #no-data>
            <div class="text-center pa-8 text-medium-emphasis">
              <template v-if="gridSearch">
                No devices match "{{ gridSearch }}".
              </template>
              <template v-else>
                <v-icon size="48" color="grey-lighten-1" class="mb-2">mdi-desktop-classic</v-icon>
                <p class="mb-1">No devices enrolled yet.</p>
                <p class="text-body-2">
                  Click "Enroll" for a one-line installer per platform — the
                  machine appears here as soon as it enrolls.
                </p>
                <!-- FR-12 — the empty state is exactly where the tour helps. -->
                <v-btn
                  size="small"
                  variant="text"
                  color="primary"
                  prepend-icon="mdi-school-outline"
                  :to="{ name: 'tutorial', params: { tenantId }, hash: '#devices' }"
                  class="mt-2"
                >
                  Walk me through it
                </v-btn>
              </template>
            </div>
          </template>
        </v-data-table-server>
      </template>

      <!-- Phone and portrait tablet (< md): the SAME server rows as the grid,
           as cards — the same search, kind filter, pagination and action menu,
           so a device is never named or offered differently by width. A card
           shows what identifies the device and what needs a person; its access
           policy and its technical details open on demand. (It used to list
           every device, unpaged, each card ~500 px tall with all six policy
           controls open, the machine's name where the grid shows the display
           name, and a separate 7-column tunnel-clients table below.) -->
      <div v-else data-tour="device-grid" class="device-cards">
        <div
          v-if="deviceStore.loading && deviceStore.items.length === 0"
          class="d-flex justify-center pa-8"
        >
          <v-progress-circular indeterminate />
        </div>
        <div
          v-else-if="deviceStore.items.length === 0"
          class="text-center pa-4 pa-md-6 pa-lg-8 text-medium-emphasis"
        >
          <template v-if="gridSearch">
            No devices match "{{ gridSearch }}".
          </template>
          <template v-else>
            <v-icon size="64" color="grey-lighten-1" class="mb-2">mdi-desktop-classic</v-icon>
            <p class="mb-2">No devices enrolled yet.</p>
            <p class="text-body-2">
              Tap "Enroll" for a one-line installer per platform — the
              machine appears here as soon as it enrolls.
            </p>
            <v-btn
              size="small"
              variant="text"
              color="primary"
              prepend-icon="mdi-school-outline"
              :to="{ name: 'tutorial', params: { tenantId }, hash: '#devices' }"
              class="mt-2"
            >
              Walk me through it
            </v-btn>
          </template>
        </div>
        <v-row v-else dense>
          <v-col
            v-for="item in deviceStore.items"
            :key="`${item.kind}:${item.id}`"
            cols="12"
            sm="6"
          >
            <v-card
              variant="outlined"
              class="device-card h-100 d-flex flex-column"
              :data-testid="`device-card-${item.id}`"
            >
              <!-- Who it is: the name a person knows it by, then what the
                   machine calls itself (unless hidden), OS, version, last seen.
                   FR-120 P4 — on a phone the card starts as this one line (the
                   name, the OS, the status, one action) and its head opens the
                   rest: ten open cards were 3.7× the desktop grid. -->
              <div
                class="d-flex ga-2 pa-3"
                :class="xs ? ['align-center', isCardOpen(item) ? 'pb-2' : 'py-1'] : ['align-start', 'pb-2']"
              >
                <component
                  :is="xs ? 'button' : 'div'"
                  :type="xs ? 'button' : undefined"
                  :aria-expanded="xs ? isCardOpen(item) : undefined"
                  :class="xs ? 'stack-toggle device-card__toggle' : 'd-flex align-start ga-2 flex-grow-1 device-card__toggle'"
                  :data-testid="xs ? `device-card-toggle-${item.id}` : undefined"
                  @click="xs && toggleCard(item)"
                >
                  <!-- FR-120 P1 — the dot only repeats the status chip beside
                       it, whose meaning opens on a tap; its own `title` reached
                       a mouse only. -->
                  <v-icon
                    :color="rowPresenceColor(item)"
                    size="small"
                    class="flex-shrink-0"
                    :class="{ 'mt-1': !xs }"
                    aria-hidden="true"
                  >
                    {{ rowPresenceIcon(item) }}
                  </v-icon>
                  <div class="flex-grow-1 device-card__head">
                    <div class="font-weight-medium text-break">
                      {{ deviceLabel(item) }}
                      <v-icon
                        v-if="xs && !isCardOpen(item)"
                        size="x-small"
                        :icon="osIcon(item.os)"
                        class="ml-1"
                        role="img"
                        :aria-label="item.os"
                      />
                    </div>
                    <div v-if="!xs || isCardOpen(item)" class="text-caption text-medium-emphasis text-break">
                      <span v-if="secondaryDeviceName(item, hideNameWhenDisplay)">{{ item.name }} · </span>
                      <v-icon size="x-small" :icon="osIcon(item.os)" class="mr-1" />{{ item.os }}
                      <span :title="versionTitle(item)"> · {{ versionLabel(item.version) }}</span>
                      <span :title="fmtDate(item.last_seen_at)"> · {{ fmtRelative(item.last_seen_at) }}</span>
                    </div>
                  </div>
                  <v-icon v-if="xs" size="small" class="flex-shrink-0" aria-hidden="true">
                    {{ isCardOpen(item) ? 'mdi-chevron-up' : 'mdi-chevron-down' }}
                  </v-icon>
                </component>
                <FactChip
                  size="small"
                  :color="rowStatusColor(item)"
                  variant="flat"
                  class="flex-shrink-0"
                  :explain="rowPresenceTitle(item)"
                >
                  {{ rowStatusLabel(item) }}
                </FactChip>
                <!-- The one action of a closed card: Connect for a device (its
                     status chip says why when it is disabled), the menu for a
                     tunnel client. An open card has both, in its actions. -->
                <template v-if="xs && !isCardOpen(item)">
                  <v-btn
                    v-if="item.kind === 'agent'"
                    icon="mdi-remote-desktop"
                    size="small"
                    variant="text"
                    color="primary"
                    class="flex-shrink-0"
                    :disabled="!item.is_online"
                    :to="{ name: 'agent-remote', params: { tenantId, agentId: item.id } }"
                    :aria-label="`Connect to ${deviceLabel(item)}`"
                  />
                  <DeviceActionsMenu
                    v-else
                    :tenant-id="tenantId"
                    :row="item"
                    :agent="agentFor(item)"
                    :client="clientFor(item)"
                    :node="nodeFor(item)"
                    :network-mounted="caps.has('network')"
                    :may-read-diagnostics="mayReadDiagnostics"
                    :update-busy="updateBusy === item.id"
                    :rotate-key-busy="rotateKeyBusy === item.id"
                    :update-blocked="updateBlockedText(agentFor(item))"
                    @action="(a: DeviceAction) => onDeviceAction(item, a)"
                  />
                </template>
              </div>
              <!-- What needs a person, and the device's own labels: the chips
                   the grid shows (docs/ui.md "needs a person"), never a chip
                   that is only a fact. -->
              <div v-if="cardHasChips(item) && (!xs || isCardOpen(item))" class="d-flex flex-wrap ga-1 px-3 pb-2">
                <v-chip
                  v-if="item.kind === 'tunnel_client'"
                  size="x-small"
                  variant="tonal"
                  color="secondary"
                >
                  tunnel
                </v-chip>
                <!-- FR-51 — the vanishing must never be a surprise. -->
                <!-- FR-120 P1 — every chip here opens its meaning on a tap
                     (FactChip), but Device configuration's, whose tap opens
                     the dialog that explains it. -->
                <FactChip
                  v-if="item.ephemeral"
                  size="x-small"
                  color="warning"
                  variant="tonal"
                  prepend-icon="mdi-clock-fast"
                  explain="Ephemeral device — removes itself after inactivity or on clean shutdown; removal is final"
                >
                  ephemeral
                </FactChip>
                <template v-if="agentFor(item)">
                  <!-- FR-103 — only when the device's credential needs someone. -->
                  <FactChip
                    v-if="credentialChip(agentFor(item)!.token_expires_at)"
                    size="x-small"
                    variant="tonal"
                    prepend-icon="mdi-key-alert"
                    :color="credentialChip(agentFor(item)!.token_expires_at)!.color"
                    :explain="credentialChip(agentFor(item)!.token_expires_at)!.tooltip"
                  >
                    {{ credentialChip(agentFor(item)!.token_expires_at)!.text }}
                  </FactChip>
                  <!-- FR-106 — the same chip as the table view's. -->
                  <FactChip
                    v-if="stallChip(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    prepend-icon="mdi-update"
                    :color="stallChip(agentFor(item)!)!.color"
                    :explain="stallChip(agentFor(item)!)!.tooltip"
                    data-testid="agent-update-stall-chip"
                  >
                    {{ stallChip(agentFor(item)!)!.text }}
                  </FactChip>
                  <!-- FR-67 P5 and #3332 — the same two markers as the table view's. -->
                  <FactChip
                    v-if="installChipFor(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    prepend-icon="mdi-package-down"
                    :color="installChipFor(agentFor(item)!)!.color"
                    :explain="installChipFor(agentFor(item)!)!.tooltip"
                    data-testid="agent-install-chip"
                  >
                    {{ installChipFor(agentFor(item)!)!.text }}
                  </FactChip>
                  <!-- FR-156 P2a — the same push marker as the table view's. -->
                  <FactChip
                    v-if="pushChipFor(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    prepend-icon="mdi-timer-sand"
                    :color="pushChipFor(agentFor(item)!)!.color"
                    :explain="pushChipFor(agentFor(item)!)!.tooltip"
                    data-testid="agent-push-chip"
                  >
                    {{ pushChipFor(agentFor(item)!)!.text }}
                  </FactChip>
                  <v-chip
                    v-if="crashChipFor(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    prepend-icon="mdi-alert-octagon-outline"
                    :color="crashChipFor(agentFor(item)!)!.color"
                    :title="crashChipFor(agentFor(item)!)!.tooltip"
                    data-testid="agent-crash-chip"
                    @click="openCrashes(agentFor(item)!)"
                  >
                    {{ crashChipFor(agentFor(item)!)!.text }}
                  </v-chip>
                  <v-chip
                    v-if="remoteConfigChip(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    :color="remoteConfigChip(agentFor(item)!)!.color"
                    :prepend-icon="remoteConfigChip(agentFor(item)!)!.icon"
                    :title="remoteConfigChip(agentFor(item)!)!.tooltip"
                    @click="openRemoteConfig(agentFor(item)!)"
                  >
                    {{ remoteConfigChip(agentFor(item)!)!.text }}
                  </v-chip>
                  <FactChip
                    v-if="keyRotationChip(agentFor(item)!)"
                    size="x-small"
                    variant="tonal"
                    :color="keyRotationChip(agentFor(item)!)!.color"
                    :prepend-icon="keyRotationChip(agentFor(item)!)!.icon"
                    :explain="keyRotationChip(agentFor(item)!)!.tooltip"
                  >
                    {{ keyRotationChip(agentFor(item)!)!.text }}
                  </FactChip>
                  <!-- FR-27 — only when the companion disagrees with the
                       daemon: the desktop is running code the daemon has
                       moved past. -->
                  <FactChip
                    v-if="companionSkew(item)"
                    size="x-small"
                    color="warning"
                    variant="tonal"
                    :explain="`roomler-desktop is on v${companionSkew(item)} while the daemon is on v${item.version} — the companion updates separately`"
                  >
                    desktop v{{ companionSkew(item) }}
                  </FactChip>
                  <!-- FR-92 P5b — keep busy, only while it is ON: the device's
                       claim, shown as such; off or unknown shows nothing. -->
                  <FactChip
                    v-if="agentFor(item)!.keep_busy?.on"
                    size="x-small"
                    color="info"
                    variant="tonal"
                    prepend-icon="mdi-cursor-default-gesture-outline"
                    :explain="keepBusyBriefTitle(agentFor(item)!.keep_busy)"
                    data-testid="agent-keep-busy-chip"
                  >
                    keep busy · {{ agentFor(item)!.keep_busy!.phase }}
                  </FactChip>
                  <!-- A device the OS has muzzled looks identical to a healthy
                       one until you connect and get a black screen. -->
                  <FactChip
                    v-for="w in permissionWarnings(agentFor(item)!)"
                    :key="w.label"
                    size="x-small"
                    color="warning"
                    variant="tonal"
                    :explain="w.tooltip"
                  >
                    {{ w.label }}
                  </FactChip>
                </template>
                <v-chip
                  v-for="t in (item.tags ?? []).slice(0, 3)"
                  :key="`tag-${t}`"
                  size="x-small"
                  variant="outlined"
                  prepend-icon="mdi-tag-outline"
                >
                  {{ t }}
                </v-chip>
                <FactChip
                  v-if="(item.tags?.length ?? 0) > 3"
                  size="x-small"
                  variant="outlined"
                  :explain="(item.tags ?? []).slice(3).join(', ')"
                >
                  +{{ (item.tags?.length ?? 0) - 3 }}
                </FactChip>
              </div>
              <!-- On demand: the policy (six controls that used to be open on
                   every card) and the technical facts. Each title says what is
                   inside, so a collapsed card still answers "how is this set?". -->
              <v-expansion-panels
                v-if="!xs || isCardOpen(item)"
                variant="accordion"
                multiple
                flat
                tile
                class="device-card__panels mt-auto"
              >
                <v-expansion-panel v-if="agentFor(item)" value="access">
                  <v-expansion-panel-title>
                    <div class="device-card__panel-title">
                      <span class="text-body-2 font-weight-medium flex-shrink-0">
                        <v-icon size="small" class="mr-1">mdi-shield-account-outline</v-icon>Access
                      </span>
                      <span class="text-caption text-medium-emphasis device-card__panel-summary">
                        {{ policySummary(agentFor(item)!.access_policy, isOwnedByMe(agentFor(item)!)).join(' · ') }}
                      </span>
                    </div>
                  </v-expansion-panel-title>
                  <v-expansion-panel-text>
                    <DeviceAccessPolicyFields
                      :agent="agentFor(item)!"
                      :busy="consentBusy === item.id"
                      :owned-by-me="isOwnedByMe(agentFor(item)!)"
                      variant="outlined"
                      @consent="(m: ConsentMode) => onConsentModeChange(agentFor(item)!, m)"
                      @prompt-owner="(v: boolean) => onPromptOwnerChange(agentFor(item)!, v)"
                      @input-mode="(m: 'free' | 'exclusive') => onInputModeChange(agentFor(item)!, m)"
                      @idle-minutes="(m: number) => onIdleMinutesChange(agentFor(item)!, m)"
                      @lock-on-end="(l: LockOnEnd) => onLockOnEndChange(agentFor(item)!, l)"
                      @rc-overlay="(m: RcOverlayMode) => onRcOverlayChange(agentFor(item)!, m)"
                    />
                  </v-expansion-panel-text>
                </v-expansion-panel>
                <v-expansion-panel value="details">
                  <v-expansion-panel-title>
                    <div class="device-card__panel-title">
                      <span class="text-body-2 font-weight-medium flex-shrink-0">
                        <v-icon size="small" class="mr-1">mdi-information-outline</v-icon>Details
                      </span>
                      <span class="text-caption text-medium-emphasis device-card__panel-summary">
                        {{ item.overlay_ip || 'no overlay address' }}
                      </span>
                    </div>
                  </v-expansion-panel-title>
                  <v-expansion-panel-text>
                    <dl class="device-card__facts text-caption">
                      <template v-if="item.overlay_ip">
                        <dt>Overlay</dt>
                        <dd class="text-mono">
                          {{ item.overlay_ip }}<br />{{ deriveOverlayV6(item.overlay_ip) }}
                        </dd>
                      </template>
                      <template v-if="item.magic_dns_fqdn || item.magic_dns_name">
                        <dt>MagicDNS</dt>
                        <dd class="text-mono">
                          {{ item.magic_dns_fqdn || item.magic_dns_name }}
                          <v-btn
                            v-if="item.magic_dns_fqdn"
                            :icon="copiedAgentId === item.magic_dns_fqdn ? 'mdi-check' : 'mdi-content-copy'"
                            size="x-small"
                            variant="text"
                            density="comfortable"
                            :aria-label="`Copy MagicDNS name for ${deviceLabel(item)}`"
                            @click="copyAgentId(item.magic_dns_fqdn!)"
                          />
                        </dd>
                      </template>
                      <!-- FR-40 — the node's public key, so a rotation is
                           visible as a changed key rather than trusted from a
                           chip. -->
                      <template v-if="item.overlay_public_key">
                        <dt>Overlay key</dt>
                        <dd class="text-mono">
                          {{ item.overlay_public_key.slice(0, 10) }}… · epoch {{ item.overlay_key_epoch ?? 0 }}
                        </dd>
                      </template>
                      <dt>Device ID</dt>
                      <dd class="text-mono">
                        {{ shortId(item.id) }}
                        <v-btn
                          :icon="copiedAgentId === item.id ? 'mdi-check' : 'mdi-content-copy'"
                          size="x-small"
                          variant="text"
                          density="comfortable"
                          :color="copiedAgentId === item.id ? 'success' : undefined"
                          :aria-label="`Copy device ID for ${deviceLabel(item)}`"
                          @click="copyAgentId(item.id)"
                        />
                      </dd>
                      <dt>Machine ID</dt>
                      <dd class="text-mono">{{ shortId(item.machine_id) }}</dd>
                      <!-- FR-100 P1a — the device's own key, as a person reads
                           it, so what a browser pins can be checked here. -->
                      <template v-if="agentFor(item)?.peer_auth_fingerprint">
                        <dt>Device key</dt>
                        <dd class="text-mono">{{ agentFor(item)!.peer_auth_fingerprint }}</dd>
                      </template>
                      <!-- FR-67 P5 — the last install's verdict, a verified one
                           too: the detail behind the marker, and on a touch
                           screen the only place a verified one is said. -->
                      <template v-if="agentFor(item) && installSentence(agentFor(item)!.capabilities?.last_install)">
                        <dt>Update</dt>
                        <dd data-testid="agent-install-sentence">
                          {{ installSentence(agentFor(item)!.capabilities?.last_install) }}
                        </dd>
                      </template>
                      <template v-if="agentFor(item) && codecChips(agentFor(item)!).length > 0">
                        <dt>Codecs</dt>
                        <dd class="d-flex flex-wrap ga-1">
                          <FactChip
                            v-for="codec in codecChips(agentFor(item)!)"
                            :key="codec.label"
                            size="x-small"
                            :color="codec.color"
                            variant="tonal"
                            :explain="codec.tooltip"
                          >
                            {{ codec.label }}
                          </FactChip>
                        </dd>
                      </template>
                      <dt>Last seen</dt>
                      <dd>{{ fmtDate(item.last_seen_at) }}</dd>
                    </dl>
                  </v-expansion-panel-text>
                </v-expansion-panel>
              </v-expansion-panels>
              <v-card-actions v-if="!xs || isCardOpen(item)" class="px-3 pt-1 pb-2">
                <v-btn
                  v-if="item.kind === 'agent'"
                  size="small"
                  variant="tonal"
                  color="primary"
                  prepend-icon="mdi-remote-desktop"
                  :disabled="!item.is_online"
                  :to="{ name: 'agent-remote', params: { tenantId, agentId: item.id } }"
                  :aria-label="`Connect to ${deviceLabel(item)}`"
                  class="flex-grow-1"
                >
                  Connect
                </v-btn>
                <v-spacer v-else />
                <DeviceActionsMenu
                  :tenant-id="tenantId"
                  :row="item"
                  :agent="agentFor(item)"
                  :client="clientFor(item)"
                  :node="nodeFor(item)"
                  :network-mounted="caps.has('network')"
                  :may-read-diagnostics="mayReadDiagnostics"
                  :update-busy="updateBusy === item.id"
                  :rotate-key-busy="rotateKeyBusy === item.id"
                  :update-blocked="updateBlockedText(agentFor(item))"
                  @action="(a: DeviceAction) => onDeviceAction(item, a)"
                />
              </v-card-actions>
            </v-card>
          </v-col>
        </v-row>
        <div
          v-if="deviceStore.totalPages > 1"
          class="d-flex flex-column align-center mt-3"
        >
          <v-pagination
            v-model="gridPage"
            :length="deviceStore.totalPages"
            :total-visible="xs ? 3 : 5"
            density="comfortable"
            size="small"
          />
          <span class="text-caption text-medium-emphasis">{{ pageRangeText }}</span>
        </div>
      </div>
    </v-card-text>
  </v-card>

  <!-- S4 — unified enrollment dialog (token + per-OS install commands
       derived from this origin; template map vitest-locked). -->
  <EnrollmentDialog
    :model-value="enrollDialogOpen"
    kind="agent"
    :token="enrollToken?.enrollment_token ?? null"
    :expires-in="enrollToken?.expires_in ?? null"
    :loading="enrollLoading"
    :error="enrollError"
    :anchor="enrollToken?.anchor === true"
    @update:model-value="(v: boolean) => { if (!v) closeEnrollDialog() }"
    @update:anchor="reissueEnrollToken"
  />

  <!-- Tunnel-client enrollment (folded from /network/tunnel-clients) -->
  <EnrollmentDialog
    :model-value="tunnelEnrollDialogOpen"
    kind="tunnel"
    :token="tunnelEnrollToken?.enrollment_token ?? null"
    :expires-in="tunnelEnrollToken?.expires_in ?? null"
    :loading="tunnelEnrollLoading"
    :error="tunnelEnrollError"
    @update:model-value="(v: boolean) => { if (!v) closeTunnelEnrollDialog() }"
  />

  <!-- Per-user column visibility + order for the unified grid. -->
  <GridColumnPickerDialog
    v-model="colDialogOpen"
    :entries="colEntries"
    @toggle="colToggle"
    @reorder="colReorder"
    @reset="colReset"
  >
    <template #append>
      <v-divider class="my-1" />
      <v-checkbox-btn
        v-model="hideNameWhenDisplay"
        density="compact"
        class="px-2"
        label="Hide device name when a display name is set"
      />
    </template>
  </GridColumnPickerDialog>

  <!-- Name / display-name / tags (both kinds; rename propagates to MagicDNS). -->
  <DeviceEditDialog
    v-model="editDialogOpen"
    :tenant-id="tenantId"
    :device="editTarget"
    @saved="onDeviceSaved"
  />

  <!-- Overlay eviction (lifted from MachinesSection; shared by devices and
       tunnel clients — the confirm copy branches on will_rejoin). -->
  <!-- FR-120 P3 — this dialog and the four below with real content (update
       all, delete, another org, routes) are full screen on a phone with their
       own close; a question that names the device wraps, because the name is
       the one thing to read before confirming. -->
  <v-dialog v-model="evictDialogOpen" max-width="540" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <span class="text-wrap" style="min-width: 0">
          {{ evictTarget?.will_rejoin
            ? `Force a new overlay address for “${nodeLabel(evictTarget)}”?`
            : `Remove “${nodeLabel(evictTarget)}” from the mesh?` }}
        </span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="evictDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        <ul class="text-body-2 mb-3 ps-4">
          <li>
            It leaves the mesh immediately — every peer drops its routes, and
            traffic to
            <span class="text-mono">{{ evictTarget?.overlay_ip }}</span>
            stops.
          </li>
          <li>
            That address is released back to this tenant's pool and may later
            be assigned to a <strong>different</strong> machine.
          </li>
          <li v-if="evictTarget?.will_rejoin">
            <strong>{{ nodeLabel(evictTarget) }}</strong> is still enrolled, so it
            rejoins automatically on its next connect — with a
            <strong>different</strong> overlay address. This does not revoke
            access; to remove the device for good, delete the device or tunnel
            client.
          </li>
          <li v-else>
            Its backing device is no longer enrolled, so it will not come back.
          </li>
        </ul>
        <v-alert type="warning" variant="tonal" density="compact" class="mb-0">
          Anything pinned to the old address stops working — firewall rules,
          scripts, and any client configured with
          <code>overlay_exit_node = "{{ evictTarget?.name }}"</code>.
        </v-alert>
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="evictDialogOpen = false">Cancel</v-btn>
        <v-btn color="error" variant="flat" :loading="evicting" @click="performEvict">
          {{ evictTarget?.will_rejoin ? 'Evict and reassign' : 'Remove from mesh' }}
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- Tunnel-client delete confirmation (folded from TunnelClientsSection) -->
  <v-dialog v-model="tunnelDeleteDialogOpen" max-width="480">
    <v-card>
      <v-card-title>Delete tunnel client?</v-card-title>
      <v-card-text>
        <p class="font-weight-medium mb-2">{{ deviceLabel(tunnelDeleteTarget) }}</p>
        <p class="text-body-2">
          Its access token is revoked and, if it joined the overlay, its node
          is evicted and the overlay address released. The CLI stays installed
          on the machine and can be re-enrolled with a new token.
        </p>
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="tunnelDeleteDialogOpen = false">Cancel</v-btn>
        <v-btn
          color="error"
          variant="flat"
          :loading="tunnelDeleting"
          @click="performTunnelDelete"
        >
          Delete
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- Crash reports modal -->
  <AgentCrashesDialog
    v-model="crashesDialogOpen"
    :tenant-id="tenantId"
    :agent-id="crashesTarget?.id ?? ''"
    :agent-name="deviceLabel(crashesTarget)"
    :health="crashSentence(crashesTarget?.capabilities?.crash_health)"
  />

  <!-- Logs viewer modal (centralized agent-log upload, rc.58/rc.59) -->
  <AgentLogsDialog
    v-model="logsDialogOpen"
    :tenant-id="tenantId"
    :agent-id="logsTarget?.id ?? ''"
    :agent-name="deviceLabel(logsTarget)"
  />

  <!-- Fleet RPC — run a command on the device, and edit the policy that
       decides whether anyone may. Both are guarded by `v-if` on the target
       so a null agent can never reach a dialog that assumes one. -->
  <DeviceConsoleDialog
    v-if="consoleTarget"
    v-model="consoleDialogOpen"
    :tenant-id="tenantId"
    :agent="consoleTarget"
  />
  <ExecPolicyDialog
    v-if="execPolicyTarget"
    v-model="execPolicyDialogOpen"
    :tenant-id="tenantId"
    :agent="execPolicyTarget"
  />
  <SshPolicyDialog
    v-if="sshPolicyTarget"
    v-model="sshPolicyDialogOpen"
    :tenant-id="tenantId"
    :agent="sshPolicyTarget"
  />
  <ExternalAccessDialog
    v-if="externalAccessTarget"
    v-model="externalAccessDialogOpen"
    :tenant-id="tenantId"
    :agent="externalAccessTarget"
    @saved="agentStore.fetchAgents(tenantId); fetchGrid()"
  />
  <RemoteConfigDialog
    v-if="remoteConfigTarget"
    v-model="remoteConfigDialogOpen"
    :tenant-id="tenantId"
    :agent="remoteConfigTarget"
    @saved="onRemoteConfigSaved"
  />

  <!-- FR-40 — rotate-overlay-key confirmation -->
  <v-dialog v-model="rotateKeyDialogOpen" max-width="520">
    <v-card>
      <!-- FR-120 P3 — the question names the device: it wraps, never clips. -->
      <v-card-title class="text-wrap">Rotate the overlay key of {{ deviceLabel(rotateKeyTarget) }}?</v-card-title>
      <v-card-text>
        The device mints a fresh WireGuard key <strong>on the device</strong>, saves it and
        re-joins the mesh under it. Every peer picks the new key up within seconds and the old
        key stops working everywhere. The server never sees a private key.
        <br /><br />
        Immediate and disruptive by design: every session this device carries in this
        organization (remote control, SSH over the overlay, tunnels) ends and reconnects.
        <template v-if="rotateKeyTarget && !rotateKeyTarget.is_online">
          <br /><br />
          The device is offline — the order is queued and runs on its next connect.
        </template>
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="rotateKeyDialogOpen = false">Cancel</v-btn>
        <v-btn
          color="warning"
          variant="flat"
          :loading="rotateKeyBusy !== null"
          @click="doRotateKey"
        >
          Rotate key
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- S1a — Update-all confirmation -->
  <v-dialog v-model="updateAllDialogOpen" max-width="480" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <span class="text-wrap" style="min-width: 0">Update all devices?</span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="updateAllDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        Sends an update to every device in this organization
        ({{ agentStore.agents.length }} total,
        {{ agentStore.agents.filter((a) => a.is_online).length }} online).
        Each roomlerd downloads the latest release, installs it and restarts.
        <template v-if="deadlineOffered">
          A roomlerd that waits for live work (a remote-control session, an SSH
          connection, a tunnel flow, a command or a file transfer) lets it end
          first, for up to the time below, then installs. One that does not wait
          installs at once, and a remote session on it drops for a few seconds.
        </template>
        <template v-else>
          Each installs at once: a remote session on an updating device drops for
          a few seconds.
        </template>
        Offline devices update on their next periodic check.
        <v-select
          v-if="deadlineOffered"
          v-model="updateDeadline"
          :items="pushDeadlineChoices"
          label="Wait for live work, at most"
          density="compact"
          variant="outlined"
          hide-details
          class="mt-4"
          data-testid="update-deadline-all"
        />
        <div v-if="wontUpdateHere.length > 0" class="mt-3">
          {{ wontUpdateHere.length }} will not take it from here:
          <ul class="ml-4">
            <li v-for="x in wontUpdateHere" :key="x.a.id">
              <strong>{{ deviceLabel(x.a) }}</strong> — {{ refusalShort(x.code) }}
            </li>
          </ul>
        </div>
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="updateAllDialogOpen = false">Cancel</v-btn>
        <v-btn color="primary" variant="flat" @click="doUpdateAll" :loading="updatingAll">
          Update all
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- FR-156 P2a — one device's update, with how long it may wait -->
  <v-dialog v-model="updateDialogOpen" max-width="480" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <!-- The question names the device: it wraps, never clips. -->
        <span class="text-wrap" style="min-width: 0">Update {{ deviceLabel(updateTarget) }}?</span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="updateDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        Its roomlerd downloads the latest release, installs it and restarts.
        <template v-if="deadlineOffered">
          If it waits for live work (a remote-control session, an SSH connection,
          a tunnel flow, a command or a file transfer), it lets that end first,
          for up to the time below, then installs. A roomlerd that does not wait
          installs at once, and a remote session on it drops for a few seconds.
        </template>
        <template v-else>
          It installs at once: a remote session on it drops for a few seconds.
        </template>
        <template v-if="updateTarget && !updateTarget.is_online">
          <br /><br />
          The device is offline: it updates on its next periodic check.
        </template>
        <v-select
          v-if="deadlineOffered"
          v-model="updateDeadline"
          :items="pushDeadlineChoices"
          label="Wait for live work, at most"
          density="compact"
          variant="outlined"
          hide-details
          class="mt-4"
          data-testid="update-deadline-one"
        />
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="updateDialogOpen = false">Cancel</v-btn>
        <v-btn color="primary" variant="flat" :loading="updateBusy !== null" @click="doUpdate">
          Update
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- Delete confirmation -->
  <v-dialog v-model="deleteDialogOpen" max-width="540" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <span class="text-wrap" style="min-width: 0">Remove this device from the tenant?</span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="deleteDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        <p class="font-weight-medium mb-3">{{ deviceLabel(deleteTarget) }}</p>
        <ul class="text-body-2 mb-3 ps-4">
          <li>
            It is evicted from the overlay mesh immediately — peers drop its
            routes, and any live remote-control or tunnel session to it ends.
          </li>
          <li>
            Its overlay address is released back to this tenant's pool and may
            later be assigned to a <strong>different</strong> machine.
          </li>
          <li>
            roomlerd stays installed on the host. It can be enrolled again with
            a new enrollment token, but it comes back with a
            <strong>new overlay address and a new name</strong>.
          </li>
        </ul>
        <v-alert type="warning" variant="tonal" density="compact" class="mb-0">
          Anything pinned to the old identity stops working — scripts using this
          device id, tunnel forwards targeting it, firewall rules on its old
          overlay address, and any client configured with
          <code>overlay_exit_node = "{{ deleteTarget?.name }}"</code>.
        </v-alert>
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="deleteDialogOpen = false">Cancel</v-btn>
        <v-btn color="error" variant="flat" @click="performDelete" :loading="deleting">
          Remove device
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- Reassign device owner (MANAGE_AGENTS) -->
  <!-- Multi-org — add an already-enrolled device to a second organization
       without touching the machine. Needs MANAGE_AGENTS in both; the picker
       only lists orgs where the caller actually has it. -->
  <v-dialog v-model="joinOrgDialogOpen" max-width="520" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <span class="text-wrap" style="min-width: 0">Add to another organization</span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="joinOrgDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        <p class="text-body-2 mb-3">
          <strong>{{ deviceLabel(joinOrgTarget) }}</strong> keeps its current enrollment and gains a
          second one. The device connects to both organizations at once; each sees only its
          own sessions, and the new org gets its own encryption key.
        </p>
        <v-alert
          v-if="joinOrgLoaded && !joinOrgSupported"
          type="warning"
          variant="tonal"
          density="compact"
          class="mb-3"
          text="This device runs a roomlerd version that predates remote org-join. Update it
                first, or enroll it at the keyboard."
        />
        <v-alert
          v-else-if="joinOrgLoaded && !joinOrgOnline"
          type="warning"
          variant="tonal"
          density="compact"
          class="mb-3"
          text="This device is offline. It has to be connected to receive the invitation."
        />
        <v-alert
          v-else-if="joinOrgLoaded && joinOrgItems.length === 0"
          type="info"
          variant="tonal"
          density="compact"
          class="mb-3"
          text="You don't manage devices in any other organization. Ask an admin there to
                grant you device management, then try again."
        />
        <v-select
          v-model="joinOrgTargetTenant"
          :items="joinOrgSelectItems"
          :loading="joinOrgLoading"
          :disabled="!joinOrgSupported || !joinOrgOnline || joinOrgItems.length === 0"
          label="Organization"
          density="compact"
          variant="outlined"
          class="mb-3"
          hide-details
        />
        <v-select
          v-model="joinOrgOverlayMode"
          :items="[
            { title: 'No mesh access (default)', value: 'off' },
            { title: 'Join the mesh (needs multi-org TUN enabled)', value: 'tun' },
          ]"
          :disabled="!joinOrgSupported || !joinOrgOnline"
          label="Private mesh"
          density="compact"
          variant="outlined"
          hide-details
        />
        <v-alert
          v-if="joinOrgOverlayMode === 'tun' && joinOrgLoaded && !joinOrgMeshReady"
          type="info"
          variant="tonal"
          density="compact"
          class="mt-3"
          text="This device's roomlerd started with a single organization, so it holds its
                network adapter exclusively. The join is applied right away, but mesh
                access begins after roomlerd restarts — the next auto-update does that."
        />
        <v-alert
          v-if="joinOrgError"
          type="error"
          variant="tonal"
          density="compact"
          class="mt-3"
          :text="joinOrgError"
        />
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="joinOrgDialogOpen = false">Cancel</v-btn>
        <v-btn
          color="primary"
          variant="flat"
          :loading="joinOrgBusy"
          :disabled="!joinOrgTargetTenant || !joinOrgSupported || !joinOrgOnline"
          @click="confirmJoinOrg"
        >
          Add device
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <v-dialog v-model="reassignDialogOpen" max-width="440">
    <v-card>
      <v-card-title>Reassign device owner</v-card-title>
      <v-card-text>
        <p class="text-body-2 mb-3">
          Owner of <strong>{{ deviceLabel(reassignTarget) }}</strong>. The owner self-controls
          without an allowlist entry, and consent (email / push) routes to them.
        </p>
        <v-select
          v-model="reassignOwnerId"
          :items="memberSelectItems"
          label="New owner"
          density="compact"
          variant="outlined"
          hide-details
        />
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="reassignDialogOpen = false">Cancel</v-btn>
        <v-btn
          color="primary"
          variant="flat"
          :loading="reassignBusy"
          :disabled="!reassignOwnerId || reassignOwnerId === reassignTarget?.owner_user_id"
          @click="confirmReassign"
        >
          Reassign
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>

  <!-- Subnet routes (mesh subnet-router, Phase 2 — MANAGE_AGENTS) -->
  <v-dialog v-model="routesDialogOpen" max-width="560" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center ga-2">
        <span class="text-wrap" style="min-width: 0">Tunnel mesh routes</span>
        <v-spacer />
        <v-btn icon="mdi-close" size="small" variant="text" aria-label="Close" @click="routesDialogOpen = false" />
      </v-card-title>
      <v-card-text>
        <p class="text-body-2 mb-3">
          CIDRs that <strong>{{ deviceLabel(routesTarget) }}</strong> advertises for the
          mesh (<code>roomler socks5</code>). A LAN target IP matching one of
          these routes is dialed by this device, so the mesh can reach other
          devices behind it (a NAS, a printer, a database host). Access is still
          gated by your <strong>Tunnel ACL</strong> — a route steers the dial, it
          doesn't authorize it.
        </p>

        <div v-if="routesDraft.length" class="d-flex flex-wrap ga-2 mb-3">
          <v-chip
            v-for="cidr in routesDraft"
            :key="cidr"
            closable
            size="small"
            variant="tonal"
            color="primary"
            prepend-icon="mdi-ip-network-outline"
            @click:close="removeRoute(cidr)"
          >
            {{ cidr }}
          </v-chip>
        </div>
        <p v-else class="text-body-2 text-medium-emphasis mb-3">
          No routes yet — this device reaches only itself.
        </p>

        <div v-if="advertisedSuggestions.length" class="mb-3">
          <p class="text-caption text-medium-emphasis mb-1">
            Advertised by the device — click to approve into the routes above:
          </p>
          <div class="d-flex flex-wrap ga-2">
            <v-chip
              v-for="cidr in advertisedSuggestions"
              :key="cidr"
              size="small"
              variant="outlined"
              color="primary"
              prepend-icon="mdi-lan-pending"
              append-icon="mdi-plus"
              @click="approveAdvertised(cidr)"
              :aria-label="`Approve advertised route ${cidr}`"
            >
              {{ cidr }}
            </v-chip>
          </div>
        </div>

        <v-text-field
          v-model="routeInput"
          label="Add route (CIDR)"
          placeholder="10.66.24.0/24"
          density="compact"
          variant="outlined"
          :error-messages="routeInputError ? [routeInputError] : []"
          append-inner-icon="mdi-plus"
          hint="e.g. 10.66.24.0/24 (subnet) or 10.66.24.53/32 (single host)"
          persistent-hint
          @click:append-inner="addRoute"
          @keyup.enter="addRoute"
        />
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="routesDialogOpen = false">Cancel</v-btn>
        <v-btn color="primary" variant="flat" :loading="routesBusy" @click="saveRoutes">
          Save
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>
</template>

<script setup lang="ts">
import { ref, computed, onBeforeUnmount, onMounted, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useDisplay } from 'vuetify'
import {
  useAgentStore,
  type Agent,
  type ConsentMode,
  type EnrollmentToken,
  type LockOnEnd,
  type RcOverlayMode,
} from '@/stores/agents'
import { codecChips, permissionWarnings } from './agentCodecChips'
import { keepBusyBriefTitle } from '@/composables/keepBusy'
import { credentialChip } from '@/utils/credentialExpiry'
import { updateStallChip } from '@/utils/updateStall'
import { crashChip, crashSentence, installChip, installSentence } from '@/utils/deviceHealth'
import { reportedVersion, versionLabel } from '@/utils/deviceVersion'
import { refusalShort, updateRefusal } from '@/utils/updateRefusal'
import {
  deadlineChoices,
  defaultDeadline,
  pushChip,
  pushFollowed,
  pushLine,
  type PushResult,
} from '@/utils/updateWait'
import AgentCrashesDialog from './AgentCrashesDialog.vue'
import AgentLogsDialog from './AgentLogsDialog.vue'
import DeviceConsoleDialog from './DeviceConsoleDialog.vue'
import ExecPolicyDialog from './ExecPolicyDialog.vue'
import SshPolicyDialog from './SshPolicyDialog.vue'
import ExternalAccessDialog from './ExternalAccessDialog.vue'
import { useCapabilitiesStore } from '@/stores/capabilities'
import RemoteConfigDialog from './RemoteConfigDialog.vue'
import EnrollmentDialog from '@/components/enroll/EnrollmentDialog.vue'
import {
  useOverlayRoutesStore,
  deriveOverlayV6,
  type OverlayNode,
} from '@/stores/overlayRoutes'
import {
  useTunnelClientStore,
  type TunnelClient,
  type TunnelEnrollmentToken,
} from '@/stores/tunnelClients'
import { useDeviceStore, type DeviceRow } from '@/stores/devices'
import { presenceColor, presenceIcon, presenceLabel, presenceTitle } from '@/utils/devicePresence'
import { useAuthStore } from '@/stores/auth'
import { useTenantStore } from '@/stores/tenant'
import { canReadDeviceDiagnostics } from '@/utils/permissions'
import { useGridColumns } from '@/composables/useGridColumns'
import { useResponsiveDialog } from '@/composables/useResponsiveDialog'
import { useOpenRows } from '@/composables/useOpenRows'
import {
  deviceLabel,
  secondaryDeviceName,
  useHideDeviceName,
} from '@/composables/useHideDeviceName'
import GridColumnPickerDialog from '@/components/common/GridColumnPickerDialog.vue'
import DeviceEditDialog, { type EditableDevice } from '@/components/admin/DeviceEditDialog.vue'
import DeviceActionsMenu, { type DeviceAction } from './DeviceActionsMenu.vue'
import DeviceAccessPolicyFields from './DeviceAccessPolicyFields.vue'
import { policySummary, rcOverlayFields, rcOverlayMode } from './devicePolicy'
import FactChip from '@/components/common/FactChip.vue'

const props = defineProps<{ tenantId: string }>()

const agentStore = useAgentStore()
const overlayStore = useOverlayRoutesStore()
const tunnelClientStore = useTunnelClientStore()
const deviceStore = useDeviceStore()
// FR-69 P9 — the overlay-key rotation, the SSH policy and the peer-relay
// policy are the network module's routes; a `remote` profile has no network
// module, and a menu item that leads to a 404 is worse than none.
const caps = useCapabilitiesStore()
const auth = useAuthStore()
// A device's crash reports and uploaded logs are MANAGE_AGENTS on the server;
// the menu leaves both out for a caller the mask says may not read them.
const tenantStore = useTenantStore()
const mayReadDiagnostics = computed(() =>
  canReadDeviceDiagnostics(tenantStore.myPermissions, tenantStore.isOwner),
)
// Declared before the grid state below — gridKind's initializer reads
// route.query.
const route = useRoute()
const router = useRouter()

// ── Unified server-driven grid state ─────────────────────────────
const gridSearch = ref('')
const gridPage = ref(1)
// Default 10 (operator, 2026-08-27): the devices page leads the product —
// a screenful beats a scroll; the footer still offers 25/50/100.
const gridPerPage = ref(10)
const gridSort = ref<string | undefined>(undefined)
const gridDir = ref<'asc' | 'desc' | undefined>(undefined)
/** Kind radio: devices-only by default — 'both' widens to tunnel clients.
 *  Mirrored to/from the `?type=` querystring (device | tunnel | both) so the
 *  dashboard's Tunnels tile can land here pre-filtered and the URL stays
 *  shareable. */
const gridKind = ref<'agent' | 'tunnel_client' | 'both'>(kindFromQuery(route.query.type))
const colDialogOpen = ref(false)

function kindFromQuery(v: unknown): 'agent' | 'tunnel_client' | 'both' {
  return v === 'tunnel' ? 'tunnel_client' : v === 'both' ? 'both' : 'agent'
}
// Query → radio (e.g. in-app navigation to ?type=tunnel while mounted).
watch(
  () => route.query.type,
  (t) => {
    const k = kindFromQuery(t)
    if (k !== gridKind.value) gridKind.value = k
  },
)
// Radio → query (replace, not push — a filter flip is not a history entry).
watch(gridKind, (k) => {
  const wanted = k === 'tunnel_client' ? 'tunnel' : k === 'both' ? 'both' : undefined
  if ((route.query.type ?? undefined) !== wanted) {
    router.replace({ query: { ...route.query, type: wanted } })
  }
})

/** Column-picker extra: collapse the Name cell to the display name alone
 *  when one is set (default ON — the machine-reported title is noise once
 *  someone has named the device). Per user+org, like the column prefs, and
 *  shared with the remote-control page's header. */
const hideNameWhenDisplay = useHideDeviceName(() => `${auth.user?.id ?? 'anon'}:${props.tenantId}`)

const deviceHeaders = computed(() => [
  // Leftmost on purpose — see the template comment (field bug 2026-05-01).
  { title: 'Actions', key: 'actions', sortable: false, width: 96 },
  { title: 'Name', key: 'name', sortable: true },
  { title: 'Kind', key: 'kind', sortable: true },
  { title: 'Status', key: 'status', sortable: true },
  { title: 'OS', key: 'os', sortable: true },
  { title: 'Overlay', key: 'overlay_ip', sortable: true },
  { title: 'MagicDNS', key: 'magic_dns', sortable: true },
  { title: 'Tags', key: 'tags', sortable: false },
  { title: 'Consent', key: 'consent', sortable: false },
  { title: 'Codecs', key: 'codecs', sortable: false },
  { title: 'Last seen', key: 'last_seen_at', sortable: true },
])
const {
  effectiveHeaders,
  entries: colEntries,
  toggle: colToggle,
  reorder: colReorder,
  reset: colReset,
  customized: colsCustomized,
} = useGridColumns({
  headers: deviceHeaders,
  gridId: 'devices',
  scope: () => `${auth.user?.id ?? 'anon'}:${props.tenantId}`,
})

function fetchGrid() {
  deviceStore
    .fetchDevices(props.tenantId, {
      page: gridPage.value,
      perPage: gridPerPage.value,
      q: gridSearch.value || undefined,
      sort: gridSort.value,
      dir: gridDir.value,
      kind: gridKind.value === 'both' ? undefined : gridKind.value,
    })
    .catch(() => {})
}

watch(gridKind, () => {
  if (gridPage.value !== 1) gridPage.value = 1 // options handler fetches
  else fetchGrid()
})

/** v-data-table-server fires this once on mount too — it is the grid's ONLY
 *  fetch trigger for page/sort changes (a separate onMounted fetch would
 *  double-load). */
function onGridOptions(opts: {
  page: number
  itemsPerPage: number
  sortBy: Array<{ key: string; order: 'asc' | 'desc' }>
}) {
  gridPage.value = opts.page
  gridPerPage.value = opts.itemsPerPage
  gridSort.value = opts.sortBy[0]?.key
  gridDir.value = opts.sortBy[0]?.order
  fetchGrid()
}

let gridSearchTimer: ReturnType<typeof setTimeout> | undefined
watch(gridSearch, () => {
  if (gridSearchTimer) clearTimeout(gridSearchTimer)
  gridSearchTimer = setTimeout(() => {
    // Back to page 1: if the page actually changes, the options handler
    // fetches; when already there, fetch directly.
    if (gridPage.value !== 1) gridPage.value = 1
    else fetchGrid()
  }, 300)
})

// Rich agent-only cells (consent selects, codec chips, the action menu)
// need the FULL Agent — the grid rows are the lean DeviceRow feed.
const agentById = computed(() => {
  const m = new Map<string, Agent>()
  for (const a of agentStore.agents) m.set(a.id, a)
  return m
})
function agentFor(row: DeviceRow): Agent | undefined {
  return row.kind === 'agent' ? agentById.value.get(row.id) : undefined
}

/** FR-106 — the "not updating" chip for a device, or `null`. Online is the
 *  reachability truth the presence column renders (`is_online`, patched live
 *  by `applyPresence`). */
function stallChip(a: Agent) {
  return updateStallChip(a.agent_version, a.is_online, a.os, agentStore.releases)
}

/** FR-67 P5 — the last install's marker for a device, or `null`: the device's
 *  own word (`capabilities.last_install`), shown beside presence and never
 *  instead of it. */
function installChipFor(a: Agent) {
  return installChip(a.capabilities?.last_install)
}

/** #3332 — the crash marker for a device, or `null`: the host's crash ladder
 *  (`capabilities.crash_health`). Its tap opens the crash reports. */
function crashChipFor(a: Agent) {
  return crashChip(a.capabilities?.crash_health)
}

/** FR-156 P2a — the row's marker for an update push, or `null`: the push this
 *  page sent the device (`sentPushes`) and the device's own word for it
 *  (`capabilities.update_wait`), shown beside presence and never instead of
 *  it. "Sent, no answer yet" until a word names the push. */
function pushChipFor(a: Agent) {
  return pushChip(a.capabilities?.update_wait, agentStore.sentPushes[a.id], Date.now())
}

/** FR-27 — the companion version to display, or `''` when there is nothing
 *  worth saying.
 *
 *  Returns a value ONLY when the companion disagrees with the daemon, because
 *  agreement is the expected state and rendering it on every row would bury
 *  the one case an operator needs to see. Absent (`undefined`) is deliberately
 *  silent rather than rendered as "unknown": it covers a pre-FR-27 agent, a
 *  host with no companion, and a failed probe alike, and guessing between them
 *  in a table cell would be worse than saying nothing. */
function companionSkew(row: DeviceRow): string {
  const cv = agentFor(row)?.companion_version
  // #3565: with no version from the daemon there is nothing to disagree with.
  const daemon = reportedVersion(row.version)
  return cv && daemon && cv !== daemon ? cv : ''
}

/** #3565 — the version's tooltip: for a device whose daemon has not reported
 *  a version yet, which program enrolled it. A row's version is its daemon's
 *  own, never the enrolling program's. */
function versionTitle(row: DeviceRow): string | undefined {
  // FR-67 P5 — a version the daemon reported carries its last install's
  // verdict, a verified one too, which shows no marker.
  if (reportedVersion(row.version)) {
    return installSentence(agentFor(row)?.capabilities?.last_install) || undefined
  }
  const p = agentFor(row)?.enrolling_program
  const by = p ? ` Enrolled by ${p.name}${p.version ? ` ${p.version}` : ''}.` : ''
  return `Its daemon has not reported its version yet: it does once it connects.${by}`
}
const clientById = computed(() => {
  const m = new Map<string, TunnelClient>()
  for (const c of tunnelClientStore.clients) m.set(c.id, c)
  return m
})
function clientFor(row: DeviceRow): TunnelClient | undefined {
  return row.kind === 'tunnel_client' ? clientById.value.get(row.id) : undefined
}
/** The row's overlay node, joined on the wire's FK (never on the name). */
function nodeFor(row: DeviceRow): OverlayNode | undefined {
  return row.kind === 'agent' ? nodeForAgent(row.id) : nodeForTunnelClient(row.id)
}

/** The one place a menu pick becomes a dialog or a request — the grid and the
 *  cards render the same `DeviceActionsMenu`, so they cannot offer different
 *  things for the same device. */
function onDeviceAction(row: DeviceRow, action: DeviceAction) {
  const a = agentFor(row)
  const node = nodeFor(row)
  switch (action) {
    case 'edit': return openEdit(row)
    case 'evict': return node ? confirmEvict(node) : undefined
    case 'delete-tunnel': {
      const c = clientFor(row)
      return c ? confirmTunnelDelete(c) : undefined
    }
  }
  if (!a) return
  switch (action) {
    case 'update': return openUpdate(a)
    case 'rotate-key': return openRotateKey(a)
    case 'crashes': return openCrashes(a)
    case 'logs': return openLogs(a)
    case 'console': return openConsole(a)
    case 'join-org': return void openJoinOrg(a)
    case 'reassign': return openReassign(a)
    case 'exec-policy': return openExecPolicy(a)
    case 'ssh-policy': return openSshPolicy(a)
    case 'external-access': return openExternalAccess(a)
    case 'remote-config': return openRemoteConfig(a)
    case 'routes': return openRoutes(a)
    case 'delete': return confirmDelete(a)
  }
}

/** Whether a card has any chip to show — an empty chip row would only add
 *  padding. Mirrors the chip row's own conditions. */
function cardHasChips(row: DeviceRow): boolean {
  if (row.kind === 'tunnel_client' || row.ephemeral || (row.tags?.length ?? 0) > 0) return true
  const a = agentFor(row)
  if (!a) return false
  return !!(
    credentialChip(a.token_expires_at) ||
    stallChip(a) ||
    installChipFor(a) ||
    pushChipFor(a) ||
    crashChipFor(a) ||
    remoteConfigChip(a) ||
    keyRotationChip(a) ||
    companionSkew(row) ||
    a.keep_busy?.on ||
    permissionWarnings(a).length > 0
  )
}

/** "11–20 of 22" under the cards' pager. */
const pageRangeText = computed(() => {
  const total = deviceStore.total
  if (total === 0) return ''
  const first = (gridPage.value - 1) * gridPerPage.value + 1
  const last = Math.min(gridPage.value * gridPerPage.value, total)
  return `${first}–${last} of ${total}`
})

// Row-level presence rendering (DeviceRow carries presence directly).
// FR-55 P4 — and why an offline agent is offline, when it said it was going
// to sleep (`utils/devicePresence.ts`).
function rowPresenceColor(r: DeviceRow): string {
  return presenceColor(r)
}
function rowPresenceIcon(r: DeviceRow): string {
  return presenceIcon(r)
}
function rowPresenceTitle(r: DeviceRow): string {
  return presenceTitle(r, fmtDate)
}
function rowStatusColor(r: DeviceRow): string {
  return rowPresenceColor(r)
}
function rowStatusLabel(r: DeviceRow): string {
  return presenceLabel(r)
}

// ── Edit name & tags ─────────────────────────────────────────────
const editDialogOpen = ref(false)
const editTarget = ref<EditableDevice | null>(null)
function openEdit(row: DeviceRow) {
  editTarget.value = {
    kind: row.kind,
    id: row.id,
    name: row.name,
    display_name: row.display_name,
    tags: row.tags,
  }
  editDialogOpen.value = true
}
function onDeviceSaved(result: {
  id: string
  name: string
  display_name?: string
  tags: string[]
  dnsRenamed?: boolean
  dnsName?: string
}) {
  deviceStore.patchRow({
    id: result.id,
    name: result.name,
    display_name: result.display_name,
    tags: result.tags,
    ...(result.dnsName ? { magic_dns_name: result.dnsName } : {}),
  })
  // Refetch so sort/search reflect the new values server-side.
  fetchGrid()
}

// ── Unified-devices join (2026-08-04): overlay node per device row. The
// wire's agent_id / tunnel_client_id FKs are the join key — the node NAME
// is a lossy, de-duplicated DNS label and must not be used for this.
const nodesByAgentId = computed(() => {
  const m = new Map<string, OverlayNode>()
  for (const n of overlayStore.nodes) if (n.agent_id) m.set(n.agent_id, n)
  return m
})
const nodesByTunnelClientId = computed(() => {
  const m = new Map<string, OverlayNode>()
  for (const n of overlayStore.nodes) if (n.tunnel_client_id) m.set(n.tunnel_client_id, n)
  return m
})
function nodeForAgent(agentId: string): OverlayNode | undefined {
  return nodesByAgentId.value.get(agentId)
}
function nodeForTunnelClient(tcId: string): OverlayNode | undefined {
  return nodesByTunnelClientId.value.get(tcId)
}
/** A node by the name a person knows its device by. `node.name` is a lossy
 *  DNS label, so the device is found on the wire's FK; the label is only the
 *  fallback (a node whose device is gone). */
function nodeLabel(n: OverlayNode | null | undefined): string {
  if (!n) return ''
  const agent = n.agent_id ? agentById.value.get(n.agent_id) : undefined
  const client = n.tunnel_client_id ? clientById.value.get(n.tunnel_client_id) : undefined
  return deviceLabel(agent ?? client ?? n)
}

// ── Overlay eviction (lifted from MachinesSection) ───────────────
const evictDialogOpen = ref(false)
const evictTarget = ref<OverlayNode | null>(null)
const evicting = ref(false)
function confirmEvict(node: OverlayNode) {
  evictTarget.value = node
  evictDialogOpen.value = true
}
async function performEvict() {
  if (!evictTarget.value) return
  evicting.value = true
  try {
    await overlayStore.evictNode(props.tenantId, evictTarget.value.id)
    evictDialogOpen.value = false
    evictTarget.value = null
    await overlayStore.fetchNodes(props.tenantId)
    fetchGrid()
  } finally {
    evicting.value = false
  }
}

// ── Tunnel clients (folded from TunnelClientsSection) ────────────
const tunnelEnrollDialogOpen = ref(false)
const tunnelEnrollToken = ref<TunnelEnrollmentToken | null>(null)
const tunnelEnrollLoading = ref(false)
const tunnelEnrollError = ref<string | null>(null)
async function openTunnelEnrollDialog() {
  tunnelEnrollDialogOpen.value = true
  tunnelEnrollLoading.value = true
  tunnelEnrollToken.value = null
  tunnelEnrollError.value = null
  try {
    tunnelEnrollToken.value = await tunnelClientStore.issueEnrollmentToken(props.tenantId)
  } catch (e) {
    tunnelEnrollError.value = (e as Error).message
  } finally {
    tunnelEnrollLoading.value = false
  }
}
function closeTunnelEnrollDialog() {
  tunnelEnrollDialogOpen.value = false
  tunnelEnrollToken.value = null
  tunnelEnrollError.value = null
  // A freshly-enrolled client shows up on the next fetch.
  tunnelClientStore.fetchTunnelClients(props.tenantId)
}

const tunnelDeleteDialogOpen = ref(false)
const tunnelDeleteTarget = ref<TunnelClient | null>(null)
const tunnelDeleting = ref(false)
function confirmTunnelDelete(c: TunnelClient) {
  tunnelDeleteTarget.value = c
  tunnelDeleteDialogOpen.value = true
}
async function performTunnelDelete() {
  if (!tunnelDeleteTarget.value) return
  tunnelDeleting.value = true
  try {
    await tunnelClientStore.deleteTunnelClient(props.tenantId, tunnelDeleteTarget.value.id)
    tunnelDeleteDialogOpen.value = false
    tunnelDeleteTarget.value = null
    await Promise.all([
      tunnelClientStore.fetchTunnelClients(props.tenantId),
      overlayStore.fetchNodes(props.tenantId),
    ])
    fetchGrid()
  } finally {
    tunnelDeleting.value = false
  }
}

// The access-policy writes. The controls and their choices live in
// `DeviceAccessPolicyFields` / `devicePolicy.ts` (one copy for the grid and
// the cards); each change lands here as one full-policy PUT.
// Agent id whose consent mode is mid-update (disables + spins that row's select).
const consentBusy = ref<string | null>(null)
// FR-116 D1 — the grid rows whose access controls are open (all closed by
// default: the row shows the summary). A new Set on each toggle, so the
// template re-reads it.
const consentOpen = ref(new Set<string>())
function toggleConsent(id: string) {
  const next = new Set(consentOpen.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  consentOpen.value = next
}
/** The card's Access line, wrapping only BETWEEN its parts ("Prompt on
 *  host · skipped for you"), so a long policy grows the row, not the column. */
function consentSummary(a: Agent): string {
  return policySummary(a.access_policy, isOwnedByMe(a))
    .map((p) => p.replace(/ /g, ' '))
    .join(' · ')
}
async function onConsentModeChange(a: Agent, mode: ConsentMode) {
  if ((a.access_policy.consent_mode ?? 'prompt') === mode) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      consent_mode: mode,
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

/** FR-27 — do I own this device? Controlling your own device skips consent
 *  server-side, so the mode select above is inert for these rows unless
 *  `prompt_owner` is on. Only the owner sees the toggle: for anyone else the
 *  mode already applies, and an always-visible row explaining someone else's
 *  exemption would be noise. */
function isOwnedByMe(a: Agent): boolean {
  return !!auth.user?.id && a.owner_user_id === auth.user.id
}

async function onPromptOwnerChange(a: Agent, prompt_owner: boolean) {
  if ((a.access_policy.prompt_owner ?? false) === prompt_owner) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      prompt_owner,
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

async function onInputModeChange(a: Agent, mode: 'free' | 'exclusive') {
  if ((a.access_policy.input_mode ?? 'free') === mode) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      input_mode: mode,
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

// FR-101 P4b-2b — `0` from the select is "none of its own" (stored as null),
// so the organization's limit alone applies.
async function onIdleMinutesChange(a: Agent, minutes: number) {
  const next = minutes > 0 ? minutes : null
  if ((a.access_policy.auto_terminate_idle_minutes ?? null) === next) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      auto_terminate_idle_minutes: next,
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

// FR-99 P3b — `never` from the select asks nothing (stored as null), so the
// device owner's own setting alone applies.
async function onLockOnEndChange(a: Agent, lock: LockOnEnd) {
  const next = lock === 'never' ? null : lock
  if ((a.access_policy.lock_on_end ?? null) === next) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      lock_on_end: next,
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

async function onRcOverlayChange(a: Agent, mode: RcOverlayMode) {
  if (rcOverlayMode(a.access_policy) === mode) return
  consentBusy.value = a.id
  try {
    await agentStore.updateAccessPolicy(props.tenantId, a.id, {
      ...a.access_policy,
      // FR-128 — both fields, so the row never says `on` and `auto` at once.
      ...rcOverlayFields(mode),
    })
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    consentBusy.value = null
  }
}

// `mobile` is below md (< 960 px): phones and portrait tablets get the cards
// (one column on a phone, two from sm), wider screens the grid. `lgAndDown`
// (≤1280) drives the codec-chip rollup so mid-width viewports don't blow past
// the Actions column.
const { smAndDown: mobile, xs, lgAndDown } = useDisplay()
// FR-120 P3 — the page's dialogs of substance cover the screen below 600 px.
const { fullscreen } = useResponsiveDialog()
// FR-120 P4 — on a phone a card is one line until its head is tapped: the
// name, the OS, the status and one action (D2). Keyed by kind as well as id,
// as the cards are (an agent and a tunnel client never share a key).
const { isOpen: isCardOpenKey, toggle: toggleCardKey } = useOpenRows<string>()
const isCardOpen = (item: DeviceRow) => isCardOpenKey(`${item.kind}:${item.id}`)
const toggleCard = (item: DeviceRow) => toggleCardKey(`${item.kind}:${item.id}`)

// The cards have no v-data-table-server to fire @update:options, so below md a
// page change fetches here. Guarded by `mobile`: on the grid the table's
// options event is the one fetch per change, and a second one would
// double-load.
watch(gridPage, () => {
  if (mobile.value) fetchGrid()
})

const enrollDialogOpen = ref(false)
const enrollLoading = ref(false)
const enrollToken = ref<EnrollmentToken | null>(null)
const enrollError = ref<string | null>(null)

// Per-row copy-feedback for the agent-id copy button. Holds the id
// of the last-copied agent for 2 s so the row's mdi-content-copy
// icon swaps to mdi-check (and back) without us having to thread
// state through each row.
const copiedAgentId = ref<string | null>(null)
let copiedAgentIdTimer: ReturnType<typeof setTimeout> | null = null

const deleteDialogOpen = ref(false)
const deleteTarget = ref<Agent | null>(null)
const deleting = ref(false)

// S1a — operator-forced self-update. Per-row busy id + a transient
// notice rendered in the info alert at the top of the card.
const updateBusy = ref<string | null>(null)
const updateNotice = ref<string | null>(null)
const updateAllDialogOpen = ref(false)
const updatingAll = ref(false)

// FR-156 P2a — an update push's deadline: how long a device that waits for
// its live work may wait before it installs. `features.update_wait` fails
// closed: until the server says its switch is on, no deadline is offered, the
// dialogs say the push installs at once, and the push says 0, which an older
// server ignores and makes true.
const deadlineOffered = computed(() => caps.feature('update_wait'))
const pushDeadlineChoices = computed(() => deadlineChoices(deadlineOffered.value))
const updateDeadline = ref(defaultDeadline(false))
const updateDialogOpen = ref(false)
const updateTarget = ref<Agent | null>(null)
// The last push's result: a summary, then a line per target.
const pushSummary = ref('')
const updateResults = ref<PushResult[]>([])

// FR-40 — overlay-key rotation (docs/fr/FR-40-overlay-key-rotation.md)
const rotateKeyDialogOpen = ref(false)
const rotateKeyTarget = ref<Agent | null>(null)
const rotateKeyBusy = ref<string | null>(null)

function openRotateKey(a: Agent) {
  rotateKeyTarget.value = a
  rotateKeyDialogOpen.value = true
}

async function doRotateKey() {
  const a = rotateKeyTarget.value
  if (!a) return
  rotateKeyBusy.value = a.id
  try {
    const res = await agentStore.rotateOverlayKey(props.tenantId, a.id)
    updateNotice.value = res.delivered
      ? `Key rotation ordered on ${deviceLabel(a)} — it mints a new key, re-joins the mesh and reports back within seconds.`
      : `${deviceLabel(a)} is offline — the key rotation is queued and runs on its next connect.`
    rotateKeyDialogOpen.value = false
    await agentStore.fetchAgents(props.tenantId)
    fetchGrid()
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    rotateKeyBusy.value = null
  }
}

/** One chip per resolved state. The states are the SERVER's resolution
 *  (`key_rotation_view`) — the client only names them. */
function keyRotationChip(
  a: Agent,
): { color: string; icon: string; text: string; tooltip: string } | null {
  const kr = a.key_rotation
  if (!kr) return null
  switch (kr.state) {
    case 'queued':
      return {
        color: 'info',
        icon: 'mdi-key-chain',
        text: 'key rotation queued',
        tooltip: 'Ordered while the device was offline; it rotates on its next connect.',
      }
    case 'delivered':
      return {
        color: 'info',
        icon: 'mdi-key-chain',
        text: 'rotating key…',
        tooltip: 'The order reached the device; waiting for its answer.',
      }
    case 'rotating':
      return {
        color: 'info',
        icon: 'mdi-key-chain',
        text: 'rotating key…',
        tooltip: 'The device minted its new key and is re-joining the mesh.',
      }
    case 'rotated':
      return {
        color: 'success',
        icon: 'mdi-key-change',
        text: `key rotated · e${kr.report?.key_epoch ?? '?'}`,
        tooltip: `Rotated ${kr.report?.reported_at ?? ''} and joined the mesh under the new key.`,
      }
    case 'reported_not_joined':
      return {
        color: 'error',
        icon: 'mdi-key-alert',
        text: 'key not re-joined',
        tooltip:
          'The device reported a rotation but has not joined the mesh under the new key — read its log.',
      }
    case 'refused':
      return {
        color: 'warning',
        icon: 'mdi-hand-back-left-outline',
        text: `key rotation refused (${kr.report?.outcome ?? 'refused'})`,
        tooltip: kr.report?.detail ?? 'The device refused the rotation order.',
      }
    case 'failed':
      return {
        color: 'error',
        icon: 'mdi-alert-circle-outline',
        text: 'key rotation failed',
        tooltip:
          kr.report?.detail ??
          'The device could not mint or save a new key; its identity is unchanged.',
      }
    case 'unsupported':
      return {
        color: 'grey',
        icon: 'mdi-update',
        text: 'roomlerd too old for key rotation',
        tooltip:
          "This device's roomlerd predates key rotation (0.4.25+). Update it — the order stays queued.",
      }
    default:
      return null
  }
}

/** FR-156 P2a — the deadline a push from here names: the one picked, or 0
 *  (at once) while no deadline is offered, as the dialogs then say. */
function pushDeadline(): number {
  return deadlineOffered.value ? updateDeadline.value : 0
}

/** FR-156 P2a — one device's update opens its dialog, with the deadline,
 *  rather than pushing on the click. */
function openUpdate(a: Agent) {
  updateTarget.value = a
  updateDeadline.value = defaultDeadline(deadlineOffered.value)
  updateDialogOpen.value = true
}

function openUpdateAll() {
  updateDeadline.value = defaultDeadline(deadlineOffered.value)
  updateAllDialogOpen.value = true
}

/** The name a push's result line gives a target: its device's, or its id
 *  for a device this page has not loaded. */
function pushTargetName(agentId: string): string {
  const a = agentById.value.get(agentId)
  return a ? deviceLabel(a) : agentId
}

/** FR-156 P2a — a push's result: the summary and each target's line, by
 *  name. The page then reads the rows again while a push it sent is open. */
function showPush(summary: string, results: PushResult[]) {
  pushSummary.value = summary
  updateResults.value = [...results].sort((x, y) =>
    pushTargetName(x.agent_id).localeCompare(pushTargetName(y.agent_id)),
  )
  followPushes()
}

async function doUpdate() {
  const a = updateTarget.value
  if (!a) return
  updateBusy.value = a.id
  try {
    const r = await agentStore.triggerUpdate(props.tenantId, a.id, pushDeadline())
    showPush(r.delivered ? 'Update sent.' : 'Update not sent: the device is offline.', [r])
    updateDialogOpen.value = false
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    updateBusy.value = null
  }
}

/** FR-156 P2a — how often the rows are read again while a push from here is
 *  open: a device answers in its heartbeats, so a closer look buys nothing. */
const PUSH_FOLLOW_MS = 30_000
let pushFollow: ReturnType<typeof setInterval> | null = null

/** Whether a push this page sent to a device on it still asks for a look. */
function anyPushFollowed(nowMs: number): boolean {
  return Object.entries(agentStore.sentPushes).some(([id, sent]) => {
    const a = agentById.value.get(id)
    return !!a && pushFollowed(a.capabilities?.update_wait, sent, nowMs)
  })
}

function followPushes() {
  if (pushFollow !== null) return
  pushFollow = setInterval(() => {
    if (!anyPushFollowed(Date.now())) return stopFollowingPushes()
    // A hidden tab skips its turn: nobody reads its rows.
    if (document.visibilityState === 'hidden') return
    agentStore.fetchAgents(props.tenantId)
    fetchGrid()
  }, PUSH_FOLLOW_MS)
}

function stopFollowingPushes() {
  if (pushFollow !== null) clearInterval(pushFollow)
  pushFollow = null
}

onBeforeUnmount(stopFollowingPushes)

// FR-67 P7 — devices that will not act on an update ordered from here, from
// their hellos: named in the dialog BEFORE the click, and greyed out on their
// own "Update…". The server refuses those pushes anyway (the source of
// truth); this only stops the dashboard promising what will not happen.
const wontUpdateHere = computed(() =>
  agentStore.agents
    .map((a) => ({ a, code: updateRefusal(a.capabilities) }))
    .filter((x) => x.code !== null),
)

function updateBlockedText(a: Agent | undefined | null): string | undefined {
  const code = updateRefusal(a?.capabilities)
  return code ? refusalShort(code) : undefined
}

async function doUpdateAll() {
  updatingAll.value = true
  try {
    const res = await agentStore.triggerUpdateAll(props.tenantId, pushDeadline())
    // FR-156 P2a — each target's line says what it does with the push: how
    // long it may wait, that it installs at once, that it is offline (it
    // updates on its next periodic check), or why it was not pushed.
    let summary = `Update sent to ${res.delivered} of ${res.requested} devices.`
    if (res.refused > 0) summary += ` ${res.refused} not updated from here.`
    showPush(summary, res.results)
    updateAllDialogOpen.value = false
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    updatingAll.value = false
  }
}

// Crash-reports modal state (Task 9 Phase 3). Re-fetches on open via
// the dialog's own watcher; no caching here.
const crashesDialogOpen = ref(false)
const crashesTarget = ref<Agent | null>(null)

function openCrashes(a: Agent) {
  crashesTarget.value = a
  crashesDialogOpen.value = true
}

// Logs-viewer modal state (rc.74). Same no-cache, fetch-on-open
// pattern as the crashes dialog — the AgentLogsDialog refetches the
// recent uploaded log batches each time it opens.
const logsDialogOpen = ref(false)
const logsTarget = ref<Agent | null>(null)

function openLogs(a: Agent) {
  logsTarget.value = a
  logsDialogOpen.value = true
}

// Fleet RPC — the device console and its policy editor. Same fetch-on-open
// pattern as the dialogs above; the console additionally reads the ORG
// kill-switch so it can explain a refusal before the operator types anything.
const consoleDialogOpen = ref(false)
const consoleTarget = ref<Agent | null>(null)

function openConsole(a: Agent) {
  consoleTarget.value = a
  consoleDialogOpen.value = true
}

const execPolicyDialogOpen = ref(false)
const execPolicyTarget = ref<Agent | null>(null)

function openExecPolicy(a: Agent) {
  execPolicyTarget.value = a
  execPolicyDialogOpen.value = true
}

const sshPolicyDialogOpen = ref(false)
const sshPolicyTarget = ref<Agent | null>(null)

function openSshPolicy(a: Agent) {
  sshPolicyTarget.value = a
  sshPolicyDialogOpen.value = true
}

const externalAccessDialogOpen = ref(false)
const externalAccessTarget = ref<Agent | null>(null)

function openExternalAccess(a: Agent) {
  externalAccessTarget.value = a
  externalAccessDialogOpen.value = true
}

const remoteConfigDialogOpen = ref(false)
const remoteConfigTarget = ref<Agent | null>(null)

function openRemoteConfig(a: Agent) {
  remoteConfigTarget.value = a
  remoteConfigDialogOpen.value = true
}

/** How long after a save the row is read again. A connected device answers
 *  within a second or two, after the read the save itself triggers, so without
 *  a second read the row would say `pending` until the next page load. */
const REMOTE_CONFIG_ANSWER_MS = 3000

function onRemoteConfigSaved() {
  const refresh = () => {
    agentStore.fetchAgents(props.tenantId)
    fetchGrid()
  }
  refresh()
  window.setTimeout(refresh, REMOTE_CONFIG_ANSWER_MS)
}

/** The row badge for a device with a pending / refused / failed config
 *  request. `null` for `applied` and for devices nobody is managing — a
 *  steady-state chip on every row is noise that trains people to stop reading
 *  the row, and the states worth interrupting for are the ones that need
 *  someone to do something. */
function remoteConfigChip(
  a: Agent,
): { color: string; icon: string; text: string; tooltip: string } | null {
  const state = a.remote_config?.state
  switch (state) {
    case 'needs_restart':
      return {
        color: 'warning',
        icon: 'mdi-restart-alert',
        text: 'restart needed',
        tooltip: 'Config saved on the device but not yet in effect.',
      }
    case 'refused':
      return {
        color: 'warning',
        icon: 'mdi-hand-back-left-outline',
        text: 'config refused',
        tooltip:
          a.remote_config?.report?.outcome === 'not_primary'
            ? 'This org is a secondary on that host; only its primary enrollment may change machine-wide config.'
            : 'The device has not opted in to remote configuration.',
      }
    case 'failed':
      return {
        color: 'error',
        icon: 'mdi-alert-circle-outline',
        text: 'config failed',
        tooltip: a.remote_config?.report?.detail ?? 'The device could not write its config.',
      }
    case 'pending':
      return {
        color: 'info',
        icon: 'mdi-clock-outline',
        text: 'config pending',
        tooltip: 'Waiting for the device: a connected one answers within seconds, an offline one when it next connects.',
      }
    case 'reports_unsupported':
    case 'push_unsupported':
      return {
        color: 'grey',
        icon: 'mdi-update',
        text: 'roomlerd too old',
        tooltip:
          state === 'push_unsupported'
            ? 'roomlerd on this device predates remote configuration; nothing is sent to it.'
            : 'roomlerd on this device applies pushed config but cannot report what it did.',
      }
    default:
      return null
  }
}

function osIcon(os: string) {
  switch (os) {
    case 'linux': return 'mdi-linux'
    case 'macos': return 'mdi-apple'
    case 'windows': return 'mdi-microsoft-windows'
    default: return 'mdi-desktop-classic'
  }
}

function fmtDate(iso: string): string {
  if (!iso) return '—'
  try {
    return new Date(iso).toLocaleString()
  } catch {
    return iso
  }
}

function fmtRelative(iso: string): string {
  if (!iso) return '—'
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return iso
  const diff = Date.now() - d.getTime()
  if (diff < 0) return 'just now'
  const mins = Math.floor(diff / 60000)
  if (mins < 1) return 'just now'
  if (mins < 60) return `${mins}m ago`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours}h ago`
  const days = Math.floor(hours / 24)
  if (days < 30) return `${days}d ago`
  const months = Math.floor(days / 30)
  if (months < 12) return `${months}mo ago`
  return `${Math.floor(months / 12)}y ago`
}

// FR-12 — `/devices?enroll=1` opens this dialog, so a tutorial step can land
// on the real thing instead of describing a button. The param is stripped
// immediately: opening MINTS a single-use enrollment token, and a bookmarked
// or refreshed URL must not keep minting them.
watch(
  () => route.query.enroll,
  (v) => {
    if (!v) return
    const { enroll: _dropped, ...rest } = route.query
    void router.replace({ query: rest })
    void openEnrollDialog()
  },
  { immediate: true },
)

// Bound as a click handler, so it takes no argument: Vue would pass the event.
async function openEnrollDialog() {
  enrollDialogOpen.value = true
  await mintEnrollToken(false)
}

/** FR-104 — the dialog's "also anchor" box: a new token, with or without the
 *  anchor claim. The one shown before stays valid until its own expiry. */
function reissueEnrollToken(anchor: boolean) {
  void mintEnrollToken(anchor)
}

async function mintEnrollToken(anchor: boolean) {
  enrollLoading.value = true
  enrollToken.value = null
  enrollError.value = null
  try {
    enrollToken.value = await agentStore.issueEnrollmentToken(props.tenantId, { anchor })
  } catch (e) {
    enrollError.value = (e as Error).message
  } finally {
    enrollLoading.value = false
  }
}

function closeEnrollDialog() {
  enrollDialogOpen.value = false
  enrollToken.value = null
}

/**
 * Copy an agent's hex ObjectId to the clipboard so the operator can
 * paste it into `roomler forward --agent <hex>` (or any other
 * CLI / API call that needs the agent identifier).
 *
 * Surfaces transient success state via [`copiedAgentId`] for 2 s —
 * the row's copy button swaps to mdi-check during that window.
 *
 * Best-effort: a clipboard-write failure is logged but otherwise
 * silently swallowed; the operator can fall back to copying from
 * the tooltip (the full id is rendered in the row's `title`
 * attribute, so a long-hover surfaces it natively).
 */
async function copyAgentId(id: string) {
  try {
    await navigator.clipboard.writeText(id)
    copiedAgentId.value = id
    if (copiedAgentIdTimer !== null) {
      clearTimeout(copiedAgentIdTimer)
    }
    copiedAgentIdTimer = setTimeout(() => {
      copiedAgentId.value = null
      copiedAgentIdTimer = null
    }, 2000)
  } catch (err) {
    console.warn('copyAgentId: clipboard write failed', err)
  }
}

/**
 * Truncate a hex id to a 6-char prefix + ellipsis for inline display.
 * The full id is always available via the cell's `title` attribute
 * (long-press / hover tooltip) and the Copy button puts the full
 * value on the clipboard. Inline truncation keeps the Agents table
 * from blowing past the Actions column on mid-width viewports.
 */
function shortId(id: string): string {
  if (!id) return '—'
  if (id.length <= 8) return id
  return `${id.slice(0, 6)}…`
}

function confirmDelete(a: Agent) {
  deleteTarget.value = a
  deleteDialogOpen.value = true
}

async function performDelete() {
  if (!deleteTarget.value) return
  deleting.value = true
  try {
    await agentStore.deleteAgent(props.tenantId, deleteTarget.value.id)
    deleteDialogOpen.value = false
    deleteTarget.value = null
    fetchGrid()
  } finally {
    deleting.value = false
  }
}

// Owner reassignment (MANAGE_AGENTS). Resolve owner_user_id → a name via the
// tenant members, and pick a new owner from that list.
// Multi-org — "Add to another organization". The target list comes from the
// server (orgs where this caller holds MANAGE_AGENTS), so the picker can
// never offer a choice that 403s.
const joinOrgDialogOpen = ref(false)
const joinOrgTarget = ref<Agent | null>(null)
const joinOrgTargetTenant = ref<string>('')
const joinOrgOverlayMode = ref<string>('off')
const joinOrgBusy = ref(false)
const joinOrgLoading = ref(false)
const joinOrgLoaded = ref(false)
const joinOrgSupported = ref(true)
const joinOrgOnline = ref(true)
// Whether picking "Join the mesh" gets a mesh now or after a restart. Only
// consulted when `tun` is selected — an `off` join never touches the TUN.
const joinOrgMeshReady = ref(true)
const joinOrgError = ref('')
const joinOrgItems = ref<
  Array<{ tenant_id: string; name: string; slug: string; already_enrolled: boolean }>
>([])
const joinOrgSelectItems = computed(() =>
  joinOrgItems.value.map((o) => ({
    title: o.already_enrolled ? `${o.name} — already added` : o.name,
    value: o.tenant_id,
    props: { disabled: o.already_enrolled },
  })),
)
async function openJoinOrg(a: Agent) {
  joinOrgTarget.value = a
  joinOrgTargetTenant.value = ''
  joinOrgOverlayMode.value = 'off'
  joinOrgError.value = ''
  joinOrgItems.value = []
  joinOrgLoaded.value = false
  joinOrgDialogOpen.value = true
  joinOrgLoading.value = true
  try {
    const res = await agentStore.fetchJoinTargets(props.tenantId, a.id)
    joinOrgItems.value = res.items
    joinOrgSupported.value = res.supported
    joinOrgOnline.value = res.online
    // Older servers omit the field; assume ready so we never invent a
    // restart warning for a device that doesn't need one.
    joinOrgMeshReady.value = res.mesh_ready !== false
  } catch (e) {
    joinOrgError.value = (e as Error).message
  } finally {
    joinOrgLoading.value = false
    joinOrgLoaded.value = true
  }
}
async function confirmJoinOrg() {
  if (!joinOrgTarget.value || !joinOrgTargetTenant.value) return
  joinOrgBusy.value = true
  joinOrgError.value = ''
  try {
    const res = await agentStore.joinOrg(
      props.tenantId,
      joinOrgTarget.value.id,
      joinOrgTargetTenant.value,
      { overlayMode: joinOrgOverlayMode.value },
    )
    joinOrgDialogOpen.value = false
    // The device enrolls itself a beat later; say what actually happened
    // rather than implying the row is already there.
    const base = res.already_enrolled
      ? `${deviceLabel(joinOrgTarget.value)} was already in that organization — its enrollment was refreshed.`
      : `${deviceLabel(joinOrgTarget.value)} is joining as "${res.label}". It appears in that organization's device list shortly.`
    // Say the quiet part: the enrollment landed, the MESH did not.
    updateNotice.value = res.restart_required
      ? `${base} Mesh access is configured but starts after the device's roomlerd restarts — the next auto-update delivers that.`
      : base
  } catch (e) {
    joinOrgError.value = (e as Error).message
  } finally {
    joinOrgBusy.value = false
  }
}

const reassignDialogOpen = ref(false)
const reassignTarget = ref<Agent | null>(null)
const reassignOwnerId = ref<string>('')
const reassignBusy = ref(false)
const memberSelectItems = computed(() =>
  agentStore.tenantMembers.map((m) => ({
    title: m.display_name || m.nickname || m.user_id,
    value: m.user_id,
  })),
)
function openReassign(a: Agent) {
  reassignTarget.value = a
  reassignOwnerId.value = a.owner_user_id
  reassignDialogOpen.value = true
}
async function confirmReassign() {
  if (!reassignTarget.value || !reassignOwnerId.value) return
  reassignBusy.value = true
  try {
    await agentStore.updateOwner(props.tenantId, reassignTarget.value.id, reassignOwnerId.value)
    reassignDialogOpen.value = false
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    reassignBusy.value = false
  }
}

// Subnet routes (mesh subnet-router, Phase 2 — MANAGE_AGENTS). Edit the agent's
// advertised route CIDRs; the mesh longest-prefix-matches a LAN target IP
// against these. The draft is applied atomically on Save via a full-replace PUT.
const routesDialogOpen = ref(false)
const routesTarget = ref<Agent | null>(null)
const routesDraft = ref<string[]>([])
const routeInput = ref('')
const routeInputError = ref<string | null>(null)
const routesBusy = ref(false)

function openRoutes(a: Agent) {
  routesTarget.value = a
  routesDraft.value = [...(a.routes ?? [])]
  routeInput.value = ''
  routeInputError.value = null
  routesDialogOpen.value = true
}

/**
 * Validate a CIDR and return its canonical network form — IPv4 host bits are
 * masked to the network address, so `10.66.24.53/24` → `10.66.24.0/24`.
 * Returns null for anything that isn't valid CIDR notation: a bare IP (no
 * prefix), a bad octet, or an out-of-range prefix. IPv6 is validated loosely
 * and returned as-typed; the server canonicalizes authoritatively (both ends
 * share the same `ipnet` semantics). Mirrors `normalize_routes` in the API.
 */
function canonicalizeCidr(raw: string): string | null {
  const t = raw.trim()
  const m = t.match(/^([^/]+)\/(\d{1,3})$/)
  if (!m) return null
  const addr = m[1]!
  const prefix = Number(m[2])
  if (addr.includes(':')) {
    // IPv6 — loose check; the server has the authoritative parser.
    if (prefix < 0 || prefix > 128 || !/^[0-9a-fA-F:]+$/.test(addr)) return null
    return `${addr}/${prefix}`
  }
  const octets = addr.split('.')
  if (octets.length !== 4) return null
  if (!octets.every((o) => /^\d{1,3}$/.test(o) && Number(o) <= 255)) return null
  if (prefix < 0 || prefix > 32) return null
  const nums = octets.map((o) => Number(o))
  const bits = ((nums[0]! << 24) | (nums[1]! << 16) | (nums[2]! << 8) | nums[3]!) >>> 0
  const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0
  const net = (bits & mask) >>> 0
  const masked = [(net >>> 24) & 255, (net >>> 16) & 255, (net >>> 8) & 255, net & 255].join('.')
  return `${masked}/${prefix}`
}

function addRoute() {
  const canonical = canonicalizeCidr(routeInput.value)
  if (!canonical) {
    routeInputError.value = 'Enter a valid CIDR, e.g. 10.66.24.0/24 or 10.66.24.53/32'
    return
  }
  if (!routesDraft.value.includes(canonical)) {
    routesDraft.value.push(canonical)
  }
  routeInput.value = ''
  routeInputError.value = null
}

function removeRoute(cidr: string) {
  routesDraft.value = routesDraft.value.filter((r) => r !== cidr)
}

/** Advertised routes the agent proposed that aren't already in the draft —
 *  canonicalized + deduped so they compare cleanly against approved routes.
 *  Approving one moves it into the routes draft (and it drops off this list). */
const advertisedSuggestions = computed<string[]>(() => {
  const adv = routesTarget.value?.advertised_routes ?? []
  const seen = new Set(routesDraft.value)
  const out: string[] = []
  for (const raw of adv) {
    const c = canonicalizeCidr(raw)
    if (c && !seen.has(c) && !out.includes(c)) out.push(c)
  }
  return out
})

/** Approve an advertised CIDR (already canonical from `advertisedSuggestions`)
 *  into the routes draft; Save then persists it to the agent's approved routes. */
function approveAdvertised(cidr: string) {
  if (!routesDraft.value.includes(cidr)) {
    routesDraft.value.push(cidr)
  }
}

async function saveRoutes() {
  if (!routesTarget.value) return
  routesBusy.value = true
  try {
    await agentStore.updateRoutes(props.tenantId, routesTarget.value.id, routesDraft.value)
    routesDialogOpen.value = false
  } catch (e) {
    agentStore.error = (e as Error).message
  } finally {
    routesBusy.value = false
  }
}

/** The two network-owned stores, loaded only where the server mounts `network`.
 *
 *  ⚠️ The TEMPLATE has always been gated (`v-if="caps.has('network')"`), but
 *  these fetches were not — so on a `remote` profile the devices page fired
 *  `/tenant/{id}/tunnel-client` and `/tenant/{id}/overlay-node` at a server
 *  that correctly does not mount them, collecting four 404s and four console
 *  errors on every visit. The server was right; the client was asking for
 *  doors it had already decided not to draw. FR-69 P9's rule is that the SPA
 *  gates on `/api/capabilities` — that has to cover what it FETCHES, not only
 *  what it renders. (Found by the FR-75 profile matrix, #1447.) */
function loadNetworkStores(tid: string) {
  if (!caps.has('network')) return
  overlayStore.fetchNodes(tid)
  tunnelClientStore.fetchTunnelClients(tid)
}

onMounted(() => {
  // The GRID's own fetch fires from @update:options on mount; the cards have
  // no such event, so below md the first page is fetched here.
  if (mobile.value) fetchGrid()
  // The rich per-device stores the action menus and the cards' agent-only
  // fields read.
  agentStore.fetchAgents(props.tenantId)
  agentStore.fetchTenantMembers(props.tenantId)
  loadNetworkStores(props.tenantId)
  // FR-106 — the release list the "not updating" chip reads (cached 30 min).
  agentStore.fetchReleases()
})

watch(() => props.tenantId, (tid) => {
  if (tid) {
    agentStore.fetchAgents(tid)
    agentStore.fetchTenantMembers(tid)
    loadNetworkStores(tid)
    // Reset the grid to a clean first page for the new org.
    gridSearch.value = ''
    if (gridPage.value !== 1) gridPage.value = 1
    else fetchGrid()
  }
})
</script>

<style scoped>
/* FR-116 D1 — the Consent cell's summary is its toggle: text-styled, a focus
   ring for the keyboard. */
.consent-toggle {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  max-width: 240px;
  white-space: normal;
  padding: 0;
  border: 0;
  background: none;
  color: inherit;
  font: inherit;
  text-align: left;
  cursor: pointer;
}
.consent-toggle:focus-visible {
  outline: 2px solid rgb(var(--v-theme-primary));
  outline-offset: 2px;
  border-radius: 4px;
}
/* Action column: keep it leftmost AND narrow so mid-width viewports never
   push it off-screen. Two icon buttons fit in ~96px. */
.agents-table :deep(th.agents-actions-col),
.agents-table :deep(td.agents-actions-col) {
  width: 96px;
  min-width: 96px;
  white-space: nowrap;
}

/* Never squeeze the columns into the viewport — every cell keeps its
   natural width (max two lines per cell: e.g. name over id·version,
   consent over input mode) and the WRAPPER scrolls horizontally.
   (House rule: wide tables scroll in their own container.) */
.agents-table :deep(.v-table__wrapper) {
  overflow-x: auto;
}
.agents-table :deep(table) {
  width: max-content;
  min-width: 100%;
}
.agents-table :deep(th),
.agents-table :deep(td) {
  white-space: nowrap;
}

/* The two stacked selects (consent / input mode) need room to render
   their labels on one line each instead of clipping. */
.agents-table :deep(.consent-select) {
  min-width: 170px;
}

/* FR-27 — the companion-version skew note. Warning-toned so it reads as
   "something here is behind", not as a second neutral fact next to the
   daemon version. */
/* The phone/tablet cards. Panel titles are one line — the policy summary
   truncates rather than pushing every card a line taller. */
.device-search--full {
  flex: 1 1 100%;
}
.device-card__head {
  min-width: 0;
}
.device-card__panels :deep(.v-expansion-panel-title) {
  min-height: 44px;
  padding: 8px 12px;
}
.device-card__panels :deep(.v-expansion-panel-title--active) {
  min-height: 44px;
}
.device-card__panels :deep(.v-expansion-panel-text__wrapper) {
  padding: 4px 12px 12px;
}
.device-card__panels :deep(.v-expansion-panel) {
  border-top: thin solid rgba(var(--v-border-color), var(--v-border-opacity));
}
.device-card__panel-title {
  display: flex;
  align-items: baseline;
  gap: 8px;
  min-width: 0;
  overflow: hidden;
}
.device-card__panel-summary {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.device-card__facts {
  display: grid;
  grid-template-columns: max-content minmax(0, 1fr);
  column-gap: 12px;
  row-gap: 4px;
  margin: 0;
}
.device-card__facts dt {
  color: rgba(var(--v-theme-on-surface), var(--v-medium-emphasis-opacity));
}
.device-card__facts dd {
  margin: 0;
  min-width: 0;
  overflow-wrap: anywhere;
}

.companion-skew {
  color: rgb(var(--v-theme-warning));
}

/* FR-156 P2a — a fleet's push lists every target: it scrolls, never
   pushes the devices below the fold. */
.push-results {
  max-height: 240px;
  overflow-y: auto;
}
</style>
