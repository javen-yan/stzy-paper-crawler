export type AccountAuthState =
  | 'valid'
  | 'expiring'
  | 'refreshing'
  | 'cooldown'
  | 'reauth_required'
  | 'vault_error'
  | 'disabled'
  | 'unknown'

export interface Account {
  name: string
  enabled: boolean
  health_label: string
  account_type_label: string
  usable: boolean
  in_cooldown?: boolean
  import_method?: string
  login_phone?: string
  fail_count?: number
  last_error?: string
  cooldown_until?: string
  last_checked_at?: string
  last_refreshed_at?: string
  auth_state?: AccountAuthState
  auth_generation?: number
  can_auto_relogin?: boolean
  token_expires_at?: number | null
  token_remaining_seconds?: number | null
  consecutive_auth_failures?: number
  relogin_cooldown_until?: string
  user_uid?: string
  duplicate_uid_warning?: boolean
  surplus_num?: number | null
  rank?: number | null
  user_type?: number | null
  last_verified_at?: string
  error?: string
}

export interface AccountHealthSummary {
  total_enabled: number
  reauth_required: number
  expiring_manual: number
  auth_expired_tasks: number
}

export interface AccountsListResponse {
  items: Account[]
  summary?: AccountHealthSummary
}

export interface AccountPayload {
  name: string
  cookie: string
  access_token: string
  user_agent: string
  request_headers_json: string
  login_phone: string
  login_password: string
  enabled: boolean
}

export interface AccountImportPayload {
  raw: string
  name?: string
}

export interface PhoneLoginPayload {
  phone: string
  password?: string
  name?: string
}
