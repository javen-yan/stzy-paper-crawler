<script setup lang="ts">
import { CircleCheck, Delete, RefreshRight } from '@element-plus/icons-vue'
import StatusTag from '../common/StatusTag.vue'
import type { Account } from '../../types/accounts'

defineProps<{ accounts: Account[] }>()
defineEmits<{
  verify: [account: Account]
  rebind: [account: Account]
  enabled: [account: Account, enabled: boolean]
  delete: [account: Account]
}>()

const importMethodText: Record<string, string> = {
  phone: '手机号',
  json: 'JSON',
  network_fetch: 'fetch',
  network_curl: 'cURL',
  token: 'Token',
  cookie: 'Cookie',
  manual: '手动',
}

function methodLabel(account: Account) {
  if (account.login_phone) return '手机号'
  return importMethodText[String(account.import_method || '')] || account.import_method || '手动'
}

function renewalLabel(account: Account) {
  if (account.can_auto_relogin) return '自动续期'
  return '手动凭据'
}

function formatRemaining(account: Account) {
  const sec = account.token_remaining_seconds
  if (sec === null || sec === undefined) {
    return account.can_auto_relogin ? '按需自动登录' : '未知'
  }
  if (sec <= 0) return '已过期'
  const days = Math.floor(sec / 86400)
  const hours = Math.floor((sec % 86400) / 3600)
  const mins = Math.floor((sec % 3600) / 60)
  if (days > 0) return `剩 ${days}天${hours}小时`
  if (hours > 0) return `剩 ${hours}小时${mins}分`
  return `剩 ${Math.max(1, mins)}分钟`
}

function statusFor(account: Account) {
  if (!account.enabled) return { status: 'cancelled', label: '停用' }
  const st = account.auth_state
  if (st === 'refreshing') return { status: 'refreshing', label: account.health_label || '刷新中' }
  if (st === 'vault_error') return { status: 'vault_error', label: account.health_label || '密钥异常' }
  if (st === 'reauth_required') return { status: 'reauth_required', label: account.health_label || '需重新登录' }
  if (st === 'cooldown' || account.in_cooldown) return { status: 'cooldown', label: account.health_label || '冷却中' }
  if (st === 'expiring') return { status: 'expiring', label: account.health_label || (account.can_auto_relogin ? '待续期' : '即将过期') }
  if (account.usable) return { status: 'valid', label: account.health_label || '正常' }
  return { status: 'failed', label: account.health_label || '异常' }
}
</script>

<template>
  <div class="account-mobile-list">
    <article v-for="account in accounts" :key="account.name" class="account-mobile-card">
      <div class="account-mobile-head">
        <div class="account-cell">
          <strong>{{ account.name }}</strong>
          <small v-if="account.login_phone">{{ account.login_phone }}</small>
          <small v-else>高级凭据导入（不支持自动续登）</small>
          <span v-if="account.duplicate_uid_warning" class="dup-uid-badge">同号重复启用，可能互相踢下线</span>
        </div>
        <StatusTag :status="statusFor(account).status" :label="statusFor(account).label" />
      </div>
      <div class="account-mobile-meta">
        <span>类型：{{ account.account_type_label || '-' }}</span>
        <span>续期：{{ renewalLabel(account) }}（{{ methodLabel(account) }}）</span>
        <span>有效期：{{ formatRemaining(account) }}</span>
        <span>额度：{{ account.surplus_num ?? '-' }}</span>
        <span>验证：{{ account.last_checked_at || account.last_verified_at || '-' }}</span>
        <span v-if="account.last_refreshed_at">续登：{{ account.last_refreshed_at }}</span>
      </div>
      <p v-if="account.last_error || account.error" class="account-mobile-error">{{ account.last_error || account.error }}</p>
      <div class="account-mobile-actions">
        <span class="account-mobile-switch">启用 <el-switch :model-value="account.enabled" @change="$emit('enabled', account, Boolean($event))" /></span>
        <el-button :icon="RefreshRight" @click="$emit('rebind', account)">{{ account.can_auto_relogin ? '重登' : '绑定' }}</el-button>
        <el-button :icon="CircleCheck" @click="$emit('verify', account)">验证</el-button>
        <el-button :icon="Delete" type="danger" plain @click="$emit('delete', account)">删除</el-button>
      </div>
    </article>
  </div>

  <el-table class="account-desktop-table" :data="accounts" empty-text="暂无账号" row-key="name">
    <el-table-column label="账号" min-width="200">
      <template #default="{ row }">
        <div class="account-cell">
          <strong>{{ row.name }}</strong>
          <small v-if="row.login_phone">{{ row.login_phone }}</small>
          <small v-else>高级凭据导入（不支持自动续登）</small>
          <span v-if="row.duplicate_uid_warning" class="dup-uid-badge">同号重复启用，可能互相踢下线</span>
        </div>
      </template>
    </el-table-column>
    <el-table-column label="状态" width="136">
      <template #default="{ row }">
        <StatusTag :status="statusFor(row).status" :label="statusFor(row).label" />
      </template>
    </el-table-column>
    <el-table-column prop="account_type_label" label="账号类型" width="110" />
    <el-table-column label="续期与有效期" min-width="175">
      <template #default="{ row }">
        <div class="account-cell">
          <span :class="row.can_auto_relogin ? 'renewal-auto' : 'renewal-manual'">
            {{ renewalLabel(row) }} · {{ methodLabel(row) }}
          </span>
          <small>有效期：{{ formatRemaining(row) }}</small>
        </div>
      </template>
    </el-table-column>
    <el-table-column label="剩余额度" width="96">
      <template #default="{ row }">{{ row.surplus_num ?? '-' }}</template>
    </el-table-column>
    <el-table-column label="最近验证 / 续登" width="175">
      <template #default="{ row }">
        <div class="account-cell">
          <span>{{ row.last_checked_at || row.last_verified_at || '-' }}</span>
          <small v-if="row.last_refreshed_at">续登：{{ row.last_refreshed_at }}</small>
        </div>
      </template>
    </el-table-column>
    <el-table-column label="错误原因" min-width="170" show-overflow-tooltip>
      <template #default="{ row }">{{ row.last_error || row.error || '-' }}</template>
    </el-table-column>
    <el-table-column label="启用" width="76" align="center">
      <template #default="{ row }">
        <el-switch :model-value="row.enabled" @change="$emit('enabled', row, Boolean($event))" />
      </template>
    </el-table-column>
    <el-table-column label="操作" width="128" align="center" fixed="right">
      <template #default="{ row }">
        <div class="table-action-icons">
          <el-tooltip :content="row.can_auto_relogin ? '重新登录 / 更新凭据' : '绑定手机号（开启自动续期）'" placement="top" :show-after="250">
            <el-button
              class="table-icon-action"
              :icon="RefreshRight"
              circle
              size="small"
              aria-label="重新登录或绑定手机号"
              @click="$emit('rebind', row)"
            />
          </el-tooltip>
          <el-tooltip content="验证账号" placement="top" :show-after="250">
            <el-button
              class="table-icon-action"
              :icon="CircleCheck"
              circle
              size="small"
              aria-label="验证账号"
              @click="$emit('verify', row)"
            />
          </el-tooltip>
          <el-tooltip content="删除账号" placement="top" :show-after="250">
            <el-button
              class="table-icon-action danger"
              :icon="Delete"
              circle
              size="small"
              aria-label="删除账号"
              @click="$emit('delete', row)"
            />
          </el-tooltip>
        </div>
      </template>
    </el-table-column>
  </el-table>
</template>

<style scoped>
.account-mobile-list {
  display: none;
}

.account-cell {
  min-width: 0;
}

.account-cell strong,
.account-cell small {
  display: block;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.account-cell small {
  margin-top: 2px;
  color: var(--app-muted);
  font-size: 12px;
}

.dup-uid-badge {
  display: inline-block;
  margin-top: 4px;
  padding: 1px 7px;
  border-radius: 999px;
  font-size: 11px;
  color: #fcd34d;
  background: rgba(245, 158, 11, 0.14);
  border: 1px solid rgba(245, 158, 11, 0.35);
}

.renewal-auto {
  color: var(--app-accent);
  font-size: 12.5px;
  font-weight: 550;
}

.renewal-manual {
  color: var(--app-warning);
  font-size: 12.5px;
  font-weight: 550;
}

@media (max-width: 760px) {
  .account-desktop-table {
    display: none;
  }

  .account-mobile-list {
    display: grid;
    gap: 10px;
  }

  .account-mobile-card {
    display: grid;
    gap: 10px;
    padding: 12px;
    border: 1px solid var(--app-border);
    border-radius: 8px;
    background: var(--app-bg-2);
  }

  .account-mobile-head {
    min-width: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 10px;
    align-items: start;
  }

  .account-mobile-meta {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 6px 10px;
    color: var(--app-muted);
    font-size: 12px;
    line-height: 1.4;
  }

  .account-mobile-meta span,
  .account-mobile-error {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .account-mobile-error {
    margin: 0;
    color: var(--app-danger);
    font-size: 12px;
  }

  .account-mobile-actions {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto auto;
    gap: 8px;
    align-items: center;
  }

  .account-mobile-actions :deep(.el-button) {
    margin-left: 0;
  }

  .account-mobile-switch {
    min-height: 36px;
    display: inline-flex;
    align-items: center;
    gap: 8px;
    color: var(--app-muted);
    font-size: 13px;
  }
}

@media (max-width: 380px) {
  .account-mobile-actions {
    grid-template-columns: 1fr 1fr;
  }

  .account-mobile-switch {
    grid-column: 1 / -1;
  }
}
</style>
