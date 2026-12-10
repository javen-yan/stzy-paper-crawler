import { computed, ref } from 'vue'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { listAccounts } from '../api/accounts'
import type { Account, AccountHealthSummary, AccountsListResponse } from '../types/accounts'

const accounts = ref<Account[]>([])
const summary = ref<AccountHealthSummary>({
  total_enabled: 0,
  reauth_required: 0,
  expiring_manual: 0,
  auth_expired_tasks: 0,
})
let realtimeBound = false
let unlistenAccounts: UnlistenFn | null = null

function applyPayload(payload: AccountsListResponse) {
  accounts.value = payload.items || []
  if (payload.summary) {
    summary.value = payload.summary
  } else {
    const enabled = accounts.value.filter((a) => a.enabled)
    const reauth = enabled.filter((a) =>
      ['reauth_required', 'vault_error'].includes(String(a.auth_state || '')),
    ).length
    const expiringManual = enabled.filter(
      (a) => a.auth_state === 'expiring' && !a.can_auto_relogin,
    ).length
    summary.value = {
      total_enabled: enabled.length,
      reauth_required: reauth,
      expiring_manual: expiringManual,
      auth_expired_tasks: summary.value.auth_expired_tasks || 0,
    }
  }
}

export function useAccounts() {
  const alertCount = computed(
    () => (summary.value.reauth_required || 0) + (summary.value.expiring_manual || 0),
  )

  async function refreshAccounts() {
    const payload = await listAccounts()
    applyPayload(payload)
    return payload
  }

  async function bindAccountRealtimeEvents() {
    if (realtimeBound) return
    realtimeBound = true
    try {
      unlistenAccounts = await listen<AccountsListResponse>('accounts:updated', (event) => {
        if (event.payload) {
          applyPayload(event.payload)
        }
      })
    } catch {
      realtimeBound = false
    }
  }

  return {
    accounts,
    summary,
    alertCount,
    applyPayload,
    refreshAccounts,
    bindAccountRealtimeEvents,
    cleanupAccountRealtime: () => {
      if (unlistenAccounts) {
        unlistenAccounts()
        unlistenAccounts = null
        realtimeBound = false
      }
    },
  }
}
