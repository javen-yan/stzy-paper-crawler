<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { ElMessageBox } from 'element-plus'
import { Refresh } from '@element-plus/icons-vue'
import AccountEditor from '../components/accounts/AccountEditor.vue'
import AccountTable from '../components/accounts/AccountTable.vue'
import EmptyState from '../components/common/EmptyState.vue'
import {
  deleteAccount,
  importAccount,
  phoneLogin,
  resumeAuthExpiredTasks,
  setAccountEnabled,
  verifyAccount,
  verifyAllAccounts,
} from '../api/accounts'
import { useAccounts } from '../composables/useAccounts'
import { useToast } from '../composables/useToast'
import type { Account, AccountImportPayload, PhoneLoginPayload } from '../types/accounts'

const toast = useToast()
const { accounts, summary, applyPayload, refreshAccounts } = useAccounts()
const loading = ref(false)
const editorRef = ref<InstanceType<typeof AccountEditor> | null>(null)

const usableCount = computed(() => accounts.value.filter((a) => a.enabled && a.usable).length)
const vipCount = computed(() =>
  accounts.value.filter((a) => String(a.account_type_label || '').toUpperCase().includes('VIP') || Number(a.surplus_num || 0) > 0).length,
)
const reauthCount = computed(() => summary.value.reauth_required || 0)
const expiringManualCount = computed(() => summary.value.expiring_manual || 0)
const authExpiredTasksCount = computed(() => summary.value.auth_expired_tasks || 0)

async function refresh() {
  await refreshAccounts()
}

async function run(work: () => Promise<void>, success: string): Promise<boolean> {
  loading.value = true
  try {
    await work()
    await refresh()
    toast.success(success)
    return true
  } catch (error) {
    await refresh().catch(() => {})
    toast.error(error)
    return false
  } finally {
    loading.value = false
  }
}

async function handlePhoneLogin(payload: PhoneLoginPayload) {
  const ok = await run(() => phoneLogin(payload).then(() => undefined), '账号已登录并保存，已开启后台自动续期')
  if (ok) editorRef.value?.closeAndReset()
}

async function handleImport(payload: AccountImportPayload) {
  const ok = await run(
    () => importAccount(payload).then(() => undefined),
    '凭据已导入；如需长期自动续期，可点击“绑定手机号”',
  )
  if (ok) editorRef.value?.closeAndReset()
}

async function handleVerify(account: Account) {
  await run(() => verifyAccount(account.name).then(() => undefined), '验证已完成')
}

async function handleVerifyAll() {
  loading.value = true
  try {
    const res = await verifyAllAccounts()
    applyPayload(res)
    toast.success('已完成全部启用账号状态检测')
  } catch (error) {
    await refresh().catch(() => {})
    toast.error(error)
  } finally {
    loading.value = false
  }
}

async function handleResumeAuthTasks() {
  loading.value = true
  try {
    const res = await resumeAuthExpiredTasks()
    await refresh()
    toast.success(res.resumed > 0 ? `已恢复 ${res.resumed} 个因登录失效暂停的任务` : '暂无可恢复的任务')
  } catch (error) {
    toast.error(error)
  } finally {
    loading.value = false
  }
}

function handleRebind(account: Account) {
  editorRef.value?.openForRebind(account)
}

async function handleEnabled(account: Account, enabled: boolean) {
  await run(() => setAccountEnabled(account.name, enabled).then(() => undefined), enabled ? '账号已启用' : '账号已停用')
}

async function handleDelete(account: Account) {
  try {
    await ElMessageBox.confirm(`确认删除账号「${account.name}」？此操作不会删除已下载文件。`, '删除账号', {
      confirmButtonText: '删除',
      cancelButtonText: '取消',
      type: 'warning',
    })
  } catch {
    return
  }
  await run(() => deleteAccount(account.name).then(() => undefined), '账号已删除')
}

onMounted(refresh)
</script>

<template>
  <div class="page-stack">
    <section class="page-hero">
      <div>
        <h2>账号管理</h2>
        <p class="hero-subtitle">添加官网登录账号，客户端会在后台自动保活与临期静默续期，并在下载时按可用状态与额度轮换。</p>
      </div>
      <div class="hero-actions">
        <el-button :icon="Refresh" :loading="loading" :disabled="!accounts.length" @click="handleVerifyAll">
          全部检测
        </el-button>
        <AccountEditor ref="editorRef" :loading="loading" @phone-login="handlePhoneLogin" @import="handleImport" />
      </div>
    </section>

    <el-alert
      v-if="authExpiredTasksCount > 0 && usableCount > 0"
      type="warning"
      show-icon
      :closable="false"
      class="auth-resume-banner"
    >
      <template #title>
        <div class="auth-resume-row">
          <span>当前有 {{ authExpiredTasksCount }} 个任务因登录失效暂停，账号池已有可用账号。</span>
          <el-button type="warning" size="small" :loading="loading" @click="handleResumeAuthTasks">
            一键恢复受影响任务
          </el-button>
        </div>
      </template>
    </el-alert>

    <el-card shadow="never">
      <template #header>
        <div class="card-header account-list-header">
          <div class="account-header-meta">
            <strong>已添加账号</strong>
            <span class="meta-pill">共 {{ accounts.length }} 个</span>
            <span class="meta-pill success">可用 {{ usableCount }}</span>
            <span v-if="vipCount > 0" class="meta-pill accent">VIP / 有额度 {{ vipCount }}</span>
            <span v-if="reauthCount > 0" class="meta-pill danger">需重登 {{ reauthCount }}</span>
            <span v-else-if="expiringManualCount > 0" class="meta-pill warning">手动凭据临期 {{ expiringManualCount }}</span>
          </div>
        </div>
      </template>
      <el-skeleton v-if="loading && !accounts.length" :rows="5" animated />
      <EmptyState
        v-else-if="!accounts.length"
        title="暂未添加账号"
        description="点击右上角「添加账号」，推荐使用手机号登录以开启后台自动续期。"
      />
      <AccountTable
        v-else
        :accounts="accounts"
        @verify="handleVerify"
        @rebind="handleRebind"
        @enabled="handleEnabled"
        @delete="handleDelete"
      />
    </el-card>
  </div>
</template>

<style scoped>
.account-header-meta {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.meta-pill {
  height: 24px;
  padding: 0 10px;
  border-radius: 999px;
  font-size: 12px;
  line-height: 24px;
  color: var(--app-muted);
  background: rgba(148, 163, 184, 0.1);
  border: 1px solid var(--app-border);
}

.meta-pill.success {
  color: var(--app-accent);
  background: var(--app-accent-soft);
  border-color: rgba(52, 211, 153, 0.28);
}

.meta-pill.accent {
  color: #a5b4fc;
  background: var(--app-primary-soft);
  border-color: rgba(129, 140, 248, 0.3);
}

.meta-pill.danger {
  color: var(--app-danger);
  background: var(--app-danger-soft);
  border-color: rgba(251, 113, 133, 0.32);
}

.meta-pill.warning {
  color: var(--app-warning);
  background: var(--app-warning-soft);
  border-color: rgba(251, 191, 36, 0.32);
}

.auth-resume-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
}
</style>
