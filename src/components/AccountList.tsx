import { useState, useEffect, useLayoutEffect, useMemo, useRef } from 'react';
import { Zap, RefreshCw, ArrowLeftRight, Trash2, Clock, UploadCloud, Plus, Gauge, UserPlus, LockKeyhole, ScanSearch } from 'lucide-react';
import { Account, AppSettings, LunaReserveWindow, RelayUsageCache, SparkWindows, effectiveKind } from '../hooks/useAccounts';
import { invoke } from '@tauri-apps/api/core';
import { openUrl } from '@tauri-apps/plugin-opener';
import { isMacOS } from '../platform';
import { AntigravityQuota, type AntigravityModelQuota } from './AntigravityQuota';
import { AgyRelayModelQuotas, RelayQuotaWindows } from './RelayQuotaWindows';
import { relayCurrentState } from '../utils/relayCurrent';
import { formatPlanLabel } from '../utils/planLabel';
import { ReferralInviteModal } from './ReferralInviteModal';
import { referralProgramForPlan, type ReferralProgram } from './referral';

const KIND_BADGE: Record<ReturnType<typeof effectiveKind>, { label: string; className: string }> = {
    chatgpt_oauth: { label: '订阅', className: 'badge kind-chatgpt' },
    openai_key: { label: 'API', className: 'badge kind-openai' },
    relay: { label: '中转', className: 'badge kind-relay' },
    antigravity_oauth: { label: 'Google', className: 'badge kind-antigravity' },
};

/** Relay 类账号在 row 上展示哪个标签。新字段 `relay_category` 是权威来源，
 * 缺失时回退到通用"中转"。 */
function relayCategoryBadge(account: Account): { label: string; className: string } {
    switch (account.relay_category) {
        case 'coding_plan':
            return { label: 'Plan', className: 'badge kind-codingplan' };
        case 'third_party':
            return { label: '三方', className: 'badge kind-thirdparty' };
        case 'aggregator':
        default:
            return { label: '中转', className: 'badge kind-relay' };
    }
}

function antigravityModelQuotas(account: Account): Record<string, AntigravityModelQuota> {
    const auth = account.auth_json as { model_quotas?: Record<string, AntigravityModelQuota> } | null;
    return auth?.model_quotas ?? {};
}

function antigravityTier(account: Account): { label: string; className: string } {
    const tier = (account.auth_json as { subscription_tier?: string } | null)?.subscription_tier?.toLowerCase();
    if (tier?.includes('ultra')) return { label: 'ULTRA', className: 'badge google-tier google-tier-ultra' };
    if (tier?.includes('pro')) return { label: 'PRO', className: 'badge google-tier google-tier-pro' };
    if (tier?.includes('plus')) return { label: 'PLUS', className: 'badge google-tier google-tier-pro' };
    if (tier === 'free' || tier?.includes('starter')) return { label: 'FREE', className: 'badge google-tier google-tier-free' };
    return { label: '套餐待同步', className: 'badge google-tier google-tier-unknown' };
}

function antigravityQuotaUpdatedAt(account: Account): string | undefined {
    return Object.values(antigravityModelQuotas(account))
        .map(quota => quota.updated_at)
        .filter((value): value is string => !!value && Number.isFinite(Date.parse(value)))
        .sort((a, b) => Date.parse(b) - Date.parse(a))[0];
}
import { useShortCountdown } from '../hooks/useCountdown';
import './AccountList.css';
import { ConfirmModal } from './ConfirmModal';

/** 把 Unix 秒到期时间格式化成本地短时间，如 "07-18 00:34" */
function fmtExpiry(ts?: number | null): string {
    if (!ts || ts <= 0) return '未知';
    return new Date(ts * 1000).toLocaleString(undefined, {
        month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
    });
}

/** 距到期还剩多少天（向下取整，过期返回 0；无时间返回 null） */
function daysLeft(ts?: number | null): number | null {
    if (!ts || ts <= 0) return null;
    return Math.max(0, Math.floor((ts - Math.floor(Date.now() / 1000)) / 86400));
}

function ResetCreditCountdown({ expiresAt }: { expiresAt?: number | null }) {
    const countdown = useShortCountdown(expiresAt ?? undefined);
    return <span className="rc-days">{countdown === '--' ? '已过期' : countdown ? `剩 ${countdown}` : ''}</span>;
}

type AccountExpiryInfo = {
    text: string;
    badge: string | null;
    tone: 'unset' | 'normal' | 'soon' | 'expired';
    title: string;
};

/** 手工账号到期日按本地自然日计算；到期当天仍显示“今天到期”。 */
function accountExpiryInfo(value?: string | null): AccountExpiryInfo {
    if (!value) {
        return { text: '未设置', badge: null, tone: 'unset', title: '点击设置账号到期日' };
    }
    const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
    if (!match) {
        return { text: value, badge: '日期异常', tone: 'expired', title: '日期格式异常，点击修正' };
    }
    const year = Number(match[1]);
    const month = Number(match[2]);
    const day = Number(match[3]);
    const parsed = new Date(Date.UTC(year, month - 1, day));
    if (parsed.getUTCFullYear() !== year || parsed.getUTCMonth() !== month - 1 || parsed.getUTCDate() !== day) {
        return { text: value, badge: '日期异常', tone: 'expired', title: '日期内容异常，点击修正' };
    }
    const now = new Date();
    const todayUtc = Date.UTC(now.getFullYear(), now.getMonth(), now.getDate());
    const expiryUtc = parsed.getTime();
    const remainingDays = Math.round((expiryUtc - todayUtc) / 86_400_000);

    if (remainingDays < 0) {
        return { text: `${value} · 已过期`, badge: '账号已到期', tone: 'expired', title: `账号于 ${value} 到期，点击修改` };
    }
    if (remainingDays === 0) {
        return { text: `${value} · 今天`, badge: '今天到期', tone: 'soon', title: '账号今天到期，点击修改' };
    }
    if (remainingDays <= 7) {
        return { text: `${value} · ${remainingDays}天`, badge: `${remainingDays}天到期`, tone: 'soon', title: `账号还有 ${remainingDays} 天到期，点击修改` };
    }
    return { text: value, badge: null, tone: 'normal', title: `账号到期日 ${value}，点击修改` };
}

function primingWindowKind(account: Account): 'five_hour' | 'weekly' {
    const seconds = account.cached_quota?.primary_window_seconds;
    if (typeof seconds === 'number' && seconds > 0) {
        return seconds >= 24 * 60 * 60 ? 'weekly' : 'five_hour';
    }
    const primaryLabel = account.cached_quota?.five_hour_label ?? '';
    if (/周|weekly|7\s*d/i.test(primaryLabel)) {
        return 'weekly';
    }
    return 'five_hour';
}


interface ResetCreditResult {
    ok: boolean;
    status_code: number;
    code: string;
    windows_reset: number;
    message: string;
    consumed_credit_id?: string | null;
    upstream_raw: string;
}

// 一条可用的「主动重置次数」（来自 GET wham/rate-limit-reset-credits）
interface ResetCreditItem {
    id: string;
    expires_at?: number | null; // Unix 秒
    granted_at?: number | null;
    title: string;
    source: string;
}

interface UsageData {
    five_hour_left: number;
    five_hour_reset: string;
    five_hour_reset_at?: number;
    five_hour_label: string;
    weekly_left: number;
    weekly_reset: string;
    weekly_reset_at?: number;
    weekly_label: string;
    plan_type: string;
    is_valid_for_cli: boolean;
    credits_balance?: number | null;
    has_credits?: boolean;
    reset_credits?: number | null;
    spark?: SparkWindows | null;
    luna_reserve?: LunaReserveWindow | null;
}

type FilterType = 'all' | 'sub' | 'google' | 'plus' | 'pro' | 'team' | 'free' | 'relay' | 'coding_plan' | 'third_party';

interface ImageQuotaObservation {
    resets_at?: number;
    limit_window_minutes?: number;
    last_success_at?: number;
    generated_24h?: number;
    generated_5h?: number;
    generated_today?: number;
    used_percent?: number;
    usage_fresh?: boolean;
    usage_resets_at?: number;
    usage_observed_at?: number;
    usage_window_minutes?: number;
    estimated_remaining_images?: number;
    estimated_window_images?: number;
}

function ImageQuotaItem({
    quota,
    fiveHourLeft,
    fiveHourResetAt,
    weeklyLeft,
    fallbackEnabled,
}: {
    quota?: ImageQuotaObservation;
    fiveHourLeft?: number;
    fiveHourResetAt?: number;
    weeklyLeft?: number;
    fallbackEnabled?: boolean;
}) {
    const windowMinutes = quota?.usage_window_minutes ?? quota?.limit_window_minutes;
    const isShared5h = typeof windowMinutes === 'number' && windowMinutes > 0 && windowMinutes <= 360;
    const useShared5h = isShared5h && typeof fiveHourLeft === 'number';
    const limited = !!quota?.resets_at && quota.resets_at > Date.now() / 1000;
    const usingTextFallback = limited
        && !!fallbackEnabled
        && (typeof fiveHourLeft !== 'number' || fiveHourLeft > 2)
        && (typeof weeklyLeft !== 'number' || weeklyLeft > 2);
    const resetTarget = limited
        ? quota?.resets_at
        : useShared5h
            ? (fiveHourResetAt ?? quota?.usage_resets_at)
            : quota?.usage_resets_at;
    const countdown = useShortCountdown(resetTarget);
    const recovered = !!quota?.resets_at && !limited;
    const known = !limited && (useShared5h || typeof quota?.used_percent === 'number');
    const remaining = limited
        ? 0
        : useShared5h
            ? Math.max(0, Math.min(100, fiveHourLeft!))
            : typeof quota?.used_percent === 'number'
                ? Math.max(0, Math.min(100, 100 - quota.used_percent))
                : undefined;
    const color = remaining === undefined ? 'neutral' : remaining > 50 ? 'green' : remaining > 20 ? 'orange' : 'red';
    const estimate = useShared5h && typeof quota?.estimated_window_images === 'number' && remaining !== undefined
        ? Math.max(0, Math.floor((quota.estimated_window_images * remaining) / 100))
        : quota?.estimated_remaining_images;
    const status = usingTextFallback
        ? '走文本兜底'
        : limited
            ? '受限'
            : recovered && !known
                ? '待验证'
                : quota?.last_success_at
                    ? '最近成功'
                    : '未知';
    const observed = quota?.usage_observed_at ? new Date(quota.usage_observed_at * 1000).toLocaleTimeString() : null;
    const poolBadge = typeof windowMinutes === 'number' && windowMinutes > 0
        ? windowMinutes >= 1200
            ? {
                label: '24h 独立池',
                style: {
                    background: 'rgba(16, 185, 129, 0.18)',
                    color: '#6ee7b7',
                    border: '1px solid rgba(16, 185, 129, 0.45)',
                },
                tip: '24h 独立生图池（1440m）：生图不消耗 5H/周文本额度。',
            }
            : windowMinutes <= 360
                ? {
                    label: '5h 共用池',
                    style: {
                        background: 'rgba(245, 158, 11, 0.18)',
                        color: '#fcd34d',
                        border: '1px solid rgba(245, 158, 11, 0.45)',
                    },
                    tip: '5h 共用池（300m）：生图会同时消耗 5H 与周文本限额。',
                }
                : {
                    label: `${windowMinutes}m 窗口`,
                    style: {
                        background: 'rgba(148, 163, 184, 0.18)',
                        color: '#cbd5e1',
                        border: '1px solid rgba(148, 163, 184, 0.4)',
                    },
                    tip: `生图限额窗口：${windowMinutes} 分钟。`,
                }
        : null;
    const title = [
        usingTextFallback
            ? '图片独立池已受限，当前自动改走 /responses 常规文本额度兜底；倒计时归零后立即切回 24h 独立池。'
            : (poolBadge ? poolBadge.tip : '图片额度独立于常规额度，按 24 小时窗口计算。'),
        '百分比来自最近一次生图的上游响应，可能滞后。',
        '张数按本机记录的出图数与百分比涨幅反算，与质量和尺寸有关，仅供参考。',
        observed ? `最近观测：${observed}` : '',
    ].filter(Boolean).join('\n');
    return (
        <div className={`quota-mini-card image-quota ${limited ? 'limited' : ''}`} title={title}>
            {remaining !== undefined && <div className={`quota-mini-bg ${color}`} style={{ width: `${remaining}%` }} />}
            <div className="quota-mini-content">
                <span className="quota-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                    <span>图片额度</span>
                    {poolBadge && (
                        <span
                            style={{
                                ...poolBadge.style,
                                fontSize: '10px',
                                lineHeight: '14px',
                                padding: '0 5px',
                                borderRadius: '4px',
                                fontWeight: 600,
                                whiteSpace: 'nowrap',
                            }}
                        >{poolBadge.label}</span>
                    )}
                </span>
                <span className="quota-time">{limited || (known && (useShared5h || quota?.usage_fresh)) ? countdown : known ? '' : '剩余未知'}</span>
                {known ? (
                    <span className={`quota-percent ${color}`}>
                        {typeof estimate === 'number' ? `约 ${estimate} 张 · ` : '估算中 · '}{Math.round(remaining ?? 0)}%
                    </span>
                ) : (
                    <span
                        className={`quota-percent ${usingTextFallback ? '' : limited ? 'red' : 'neutral'}`}
                        style={usingTextFallback ? { color: '#93c5fd', fontWeight: 600 } : undefined}
                    >{status}</span>
                )}
            </div>
            {(quota?.generated_5h != null || quota?.generated_today != null || quota?.generated_24h != null || quota?.estimated_window_images != null) && (
                <span className="image-generated-count">
                    {[
                        quota?.generated_5h != null
                            ? (isShared5h ? `本5h ${quota.generated_5h}张` : `近5h ${quota.generated_5h}张`)
                            : '',
                        quota?.generated_today != null
                            ? `今日 ${quota.generated_today}张`
                            : (quota?.generated_24h != null ? `近24h 已记录 ${quota.generated_24h}张` : ''),
                        quota?.estimated_window_images != null
                            ? (isShared5h ? `上5h出图 ${quota.estimated_window_images} 张` : `每窗口约 ${quota.estimated_window_images} 张`)
                            : '',
                    ].filter(Boolean).join(' · ')}
                </span>
            )}
        </div>
    );
}

interface AccountListProps {
    accounts: Account[];
    currentId: string | null;
    settings: AppSettings;
    onSwitch: (id: string) => void | Promise<void>;
    onDelete: (id: string) => void;
    onUpdateAccount: (id: string, name?: string, notes?: string, accountExpiresAt?: string) => Promise<void>;
    onUpdateSettings: (settings: AppSettings) => void | Promise<void>;
    onRefreshComplete?: () => void | Promise<void>;
    onAddAccount?: () => void;
    /** 登录失效的 ChatGPT 号：打开授权窗口并预选它绑定的节点，令牌写回原账号 */
    onReauthAccount?: (account: Account) => void;
    onAddRelay?: () => void;
    onRefreshUsage?: () => void;
    usageLoading?: boolean;
}

/** Team / Business 等工作区账号的 workspace id（auth.json 的 tokens.account_id）；个人套餐返回 null。 */
function teamWorkspace(authJson: unknown, planType?: string | null): string | null {
    const plan = (planType ?? '').toLowerCase();
    if (!plan || ['free', 'plus', 'pro', 'go', 'prolite'].includes(plan)) return null;
    const id = (authJson as { tokens?: { account_id?: unknown } } | null)?.tokens?.account_id;
    return typeof id === 'string' && id.trim() ? id.trim() : null;
}

/** 同一个 workspace 固定同一种颜色，方便一眼看出哪些号是一组。 */
function workspaceHue(id: string): number {
    let h = 0;
    for (const c of id) h = (h * 31 + c.charCodeAt(0)) >>> 0;
    return h % 360;
}

export function AccountList({
    accounts,
    currentId,
    settings,
    onSwitch,
    onAddAccount,
    onReauthAccount,
    onAddRelay,
    onRefreshUsage,
    usageLoading,
    onDelete,
    onUpdateAccount,
    onUpdateSettings,
    onRefreshComplete,
}: AccountListProps) {
    const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
    const [rotationBusy, setRotationBusy] = useState<Set<string>>(new Set());
    const [proxyNodes, setProxyNodes] = useState<{ name: string; port: number; group: string }[]>([]);
    const [proxyBusy, setProxyBusy] = useState<Set<string>>(new Set());
    const [priorityBusy, setPriorityBusy] = useState<Set<string>>(new Set());
    const [syncingCpm, setSyncingCpm] = useState(false);
    useEffect(() => {
        let alive = true;
        invoke<{ name: string; port: number; group: string }[]>('list_proxy_nodes')
            .then(list => { if (alive) setProxyNodes(list || []); })
            .catch(() => {});
        return () => { alive = false; };
    }, []);
    const setProxyNode = async (id: string, node: string | null) => {
        setProxyBusy(prev => new Set(prev).add(id));
        try {
            await invoke<string[]>('set_account_proxy_node', { id, node });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
            setTimeout(() => setPushToast(null), 5000);
        } finally {
            setProxyBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const [integrityBusy, setIntegrityBusy] = useState<Set<string>>(new Set());
    const checkModelIntegrity = async (id: string, name: string) => {
        setIntegrityBusy(prev => new Set(prev).add(id));
        try {
            const status = await invoke<'genuine' | 'downgraded'>('check_model_integrity', { id });
            setPushToast(status === 'downgraded'
                ? { type: 'error', text: `${name}：模型已被降级为 luna` }
                : { type: 'success', text: `${name}：模型正常，是真 6.3-astra` });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: `${name}：模型检测未得出结论：${String(error)}` });
        } finally {
            setTimeout(() => setPushToast(null), 6000);
            setIntegrityBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const setImagePriority = async (id: string, priority: number) => {
        setPriorityBusy(prev => new Set(prev).add(id));
        try {
            await invoke<number>('set_account_image_priority', { id, priority });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
            setTimeout(() => setPushToast(null), 5000);
        } finally {
            setPriorityBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const setImageMaxConcurrency = async (id: string, maxConcurrency: number | null) => {
        setPriorityBusy(prev => new Set(prev).add(id));
        try {
            await invoke<number | null>('set_account_image_max_concurrency', {
                id,
                maxConcurrency,
            });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
            setTimeout(() => setPushToast(null), 5000);
        } finally {
            setPriorityBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const setMinWeeklyLeft = async (id: string, minWeeklyLeftPct: number | null) => {
        setPriorityBusy(prev => new Set(prev).add(id));
        try {
            await invoke<number | null>('set_account_min_weekly_left', {
                id,
                minWeeklyLeftPct,
            });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
            setTimeout(() => setPushToast(null), 5000);
        } finally {
            setPriorityBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const handleSyncCpmProxies = async () => {
        setSyncingCpm(true);
        try {
            const res = await invoke<{ updated: number; matched: number }>('sync_accounts_proxy_from_cpm');
            setPushToast({
                type: 'success',
                text: `CPM 节点对齐完成：更新 ${res.updated} 个账号（共匹配 ${res.matched} 个，其余走默认 Clash Verge）`,
            });
            setTimeout(() => setPushToast(null), 5000);
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
            setTimeout(() => setPushToast(null), 5000);
        } finally {
            setSyncingCpm(false);
        }
    };
    const setRotation = async (id: string, pool: 'text' | 'image', enabled: boolean) => {
        setRotationBusy(prev => new Set(prev).add(id));
        try {
            await invoke('set_account_rotation', { id, pool, enabled });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
        } finally {
            setRotationBusy(prev => { const next = new Set(prev); next.delete(id); return next; });
        }
    };
    const [refreshingIds, setRefreshingIds] = useState<Set<string>>(new Set());
    const [copiedId, setCopiedId] = useState<string | null>(null);
    const [switchingIds, setSwitchingIds] = useState<Set<string>>(new Set());
    const [usageMap, setUsageMap] = useState<Record<string, UsageData>>({});
    const [isRefreshingAll, setIsRefreshingAll] = useState(false);
    const [searchQuery, setSearchQuery] = useState('');
    const [filter, setFilter] = useState<FilterType>('all');
    const [invalidIds, setInvalidIds] = useState<Set<string>>(new Set());
    const [bannedIds, setBannedIds] = useState<Set<string>>(new Set());
    const [accountToDelete, setAccountToDelete] = useState<{ id: string, name: string } | null>(null);
    const [pushingIds, setPushingIds] = useState<Set<string>>(new Set());
    const [pushToast, setPushToast] = useState<{ type: 'success' | 'error'; text: string } | null>(null);
    // Relay 类型账号的余额缓存（与 ChatGPT usage 独立）
    const [relayUsageMap, setRelayUsageMap] = useState<Record<string, RelayUsageCache>>({});
    const [cookieEditor, setCookieEditor] = useState<{ id: string; name: string; value: string } | null>(null);
    const [savingCookie, setSavingCookie] = useState(false);
    // Codex 邀请弹窗
    const [inviteModal, setInviteModal] = useState<{ id: string; name: string; program: ReferralProgram } | null>(null);
    // Codex 启动：用该账号在隔离 CODEX_HOME 直连下开一个真 codex 终端
    const [launchingIds, setLaunchingIds] = useState<Set<string>>(new Set());
    // 主动重置：点徽章先弹窗列出所有重置次数（含到期时间），再消耗一次
    const [resetModal, setResetModal] = useState<{ id: string; name: string; credits: number | null } | null>(null);
    const resetQueryVersion = useRef(0);
    const [resetting, setResetting] = useState(false);
    const [savingPriority, setSavingPriority] = useState(false);
    const [resetList, setResetList] = useState<ResetCreditItem[] | null>(null);
    const [resetListLoading, setResetListLoading] = useState(false);
    const [resetListError, setResetListError] = useState<string | null>(null);
    // 月抛账号到期日：手工维护，与 OAuth token 的 expires_at 完全分开。
    const [expiryEditor, setExpiryEditor] = useState<{ id: string; name: string; value: string } | null>(null);
    const [savingExpiry, setSavingExpiry] = useState(false);
    const [expiryError, setExpiryError] = useState<string | null>(null);
    // 周期保鲜：跨过 reset_at 后按账号发一次最小 Codex 请求。
    const [primeEditor, setPrimeEditor] = useState<{
        id: string;
        name: string;
        fiveHour: boolean;
        weekly: boolean;
        mode: 'five_hour' | 'weekly';
        lastAttempt?: string | null;
        lastSuccess?: string | null;
        lastError?: string | null;
    } | null>(null);
    const [savingPrime, setSavingPrime] = useState(false);
    const [primeError, setPrimeError] = useState<string | null>(null);
    const autoReload = settings.auto_reload_ide;
    const setAutoReload = (val: boolean) => onUpdateSettings({ ...settings, auto_reload_ide: val });

    const togglePriority = async (id: string) => {
        if (savingPriority) return;
        setSavingPriority(true);
        try {
            await invoke('set_priority_account', {
                id: settings.priority_account_id === id ? null : id,
                expectedRevision: settings.priority_revision ?? 0,
            });
            await onRefreshComplete?.();
        } catch (error) {
            setPushToast({ type: 'error', text: String(error) });
        } finally {
            setSavingPriority(false);
        }
    };

    const saveAccountExpiry = async () => {
        if (!expiryEditor || savingExpiry) return;
        setSavingExpiry(true);
        setExpiryError(null);
        try {
            await onUpdateAccount(expiryEditor.id, undefined, undefined, expiryEditor.value);
            if (settings.remote_mode === 'client' || settings.remote_mode === 'solo') {
                try {
                    await invoke('remote_push_account', { id: expiryEditor.id });
                } catch (err) {
                    throw new Error(`本地已保存，但同步 Server 失败：${String(err)}`);
                }
            }
            onRefreshComplete?.();
            setExpiryEditor(null);
        } catch (err) {
            setExpiryError(String(err));
        } finally {
            setSavingExpiry(false);
        }
    };

    const saveWindowPriming = async () => {
        if (!primeEditor || savingPrime) return;
        setSavingPrime(true);
        setPrimeError(null);
        try {
            await invoke('set_account_window_priming', {
                id: primeEditor.id,
                fiveHourEnabled: primeEditor.fiveHour,
                weeklyEnabled: primeEditor.weekly,
            });
            if (settings.remote_mode === 'client' || settings.remote_mode === 'solo') {
                try {
                    await invoke('remote_push_account', { id: primeEditor.id });
                } catch (err) {
                    throw new Error(`本地已保存，但同步 Server 失败：${String(err)}`);
                }
            }
            onRefreshComplete?.();
            setPrimeEditor(null);
        } catch (err) {
            setPrimeError(String(err));
        } finally {
            setSavingPrime(false);
        }
    };

    const retryWindowPriming = async () => {
        if (!primeEditor || savingPrime) return;
        setSavingPrime(true);
        setPrimeError(null);
        try {
            await invoke('retry_account_window_priming', { id: primeEditor.id });
            if (settings.remote_mode === 'client' || settings.remote_mode === 'solo') {
                await invoke('remote_push_account', { id: primeEditor.id });
            }
            onRefreshComplete?.();
            setPrimeEditor(null);
        } catch (err) {
            setPrimeError(String(err));
        } finally {
            setSavingPrime(false);
        }
    };

    const handleCopy = (id: string, text: string) => {
        navigator.clipboard.writeText(text).then(() => {
            setCopiedId(id);
            setTimeout(() => setCopiedId(null), 2000);
        });
    };

    const handleLaunchCodex = async (id: string, name: string) => {
        if (launchingIds.has(id)) return;
        setLaunchingIds(prev => new Set(prev).add(id));
        try {
            const msg = await invoke<string>('open_codex_terminal', { id });
            setPushToast({ type: 'success', text: msg || `${name} 已打开 codex 终端` });
        } catch (e) {
            setPushToast({ type: 'error', text: `${name} 启动失败：${String(e)}` });
        } finally {
            setLaunchingIds(prev => { const n = new Set(prev); n.delete(id); return n; });
            setTimeout(() => setPushToast(null), 4000);
        }
    };

    // 点 🔄 徽章：开弹窗并拉取该号所有可用重置次数（含各自到期时间）
    const openResetModal = async (id: string, name: string, credits: number | null) => {
        if (resetting) return;
        const version = ++resetQueryVersion.current;
        setResetModal({ id, name, credits });
        setResetList(null);
        setResetListError(null);
        setResetListLoading(true);
        try {
            const items = await invoke<ResetCreditItem[]>('list_reset_credits', { id });
            if (version !== resetQueryVersion.current) return;
            setResetList(items);
        } catch (e) {
            if (version !== resetQueryVersion.current) return;
            setResetListError(humanizeRefreshError(String(e)));
        } finally {
            if (version === resetQueryVersion.current) setResetListLoading(false);
        }
    };

    const closeResetModal = () => {
        if (resetting) return;
        resetQueryVersion.current++;
        setResetModal(null);
        setResetList(null);
        setResetListError(null);
    };

    // 消耗完成后无条件关弹窗（绕过 resetting 守卫，因为此刻 resetting 还为 true）
    const closeResetModalForce = () => {
        setResetModal(null);
        setResetList(null);
        setResetListError(null);
    };

    const handleConsumeReset = async () => {
        if (!resetModal || resetting || resetListLoading || resetListError || !resetList?.length) return;
        const { id, name } = resetModal;
        // 记下当前列表，成功后用 consumed_credit_id 反查「烧掉的是哪条」
        const listSnapshot = resetList;
        setResetting(true);
        try {
            const res = await invoke<ResetCreditResult>('consume_reset_credit', { id });
            closeResetModalForce();
            let text = `${name}：${res.message}`;
            if (res.ok && res.consumed_credit_id && listSnapshot) {
                const burned = listSnapshot.find(c => c.id === res.consumed_credit_id);
                if (burned?.expires_at) {
                    text = `${name}：${res.message}（消耗了到期 ${fmtExpiry(burned.expires_at)} 的那条）`;
                }
            }
            setPushToast({ type: res.ok ? 'success' : 'error', text });
            // 重置成功(或 nothing_to_reset)后重拉一次 quota，刷新限额条 + 剩余次数
            if (res.ok || res.code === 'nothing_to_reset') {
                await handleRefreshOne(id);
            }
        } catch (e) {
            closeResetModalForce();
            setPushToast({ type: 'error', text: `${name} 重置失败：${humanizeRefreshError(String(e))}` });
        } finally {
            setResetting(false);
            setTimeout(() => setPushToast(null), 5000);
        }
    };

    const openInvite = (id: string, name: string, program: ReferralProgram) => setInviteModal({ id, name, program });

    // 初始化数据
    useEffect(() => {
        const initialUsage: Record<string, UsageData> = {};
        const initialInvalids = new Set<string>();
        const initialBanned = new Set<string>();
        const initialRelayUsage: Record<string, RelayUsageCache> = {};

        accounts.forEach(acc => {
            if (acc.is_banned) {
                initialBanned.add(acc.id);
                initialInvalids.add(acc.id);
            } else if (acc.is_token_invalid || acc.is_logged_out) {
                initialInvalids.add(acc.id);
            }
            if (acc.relay_usage_cache) {
                initialRelayUsage[acc.id] = acc.relay_usage_cache;
            }
            if (acc.cached_quota) {
                const isValid = acc.cached_quota.is_valid_for_cli !== false;
                initialUsage[acc.id] = {
                    five_hour_left: acc.cached_quota.five_hour_left,
                    five_hour_reset: acc.cached_quota.five_hour_reset,
                    five_hour_reset_at: acc.cached_quota.five_hour_reset_at,
                    five_hour_label: acc.cached_quota.five_hour_label || '5H 限额',
                    weekly_left: acc.cached_quota.weekly_left,
                    weekly_reset: acc.cached_quota.weekly_reset,
                    weekly_reset_at: acc.cached_quota.weekly_reset_at,
                    weekly_label: acc.cached_quota.weekly_label || '周限额',
                    plan_type: acc.cached_quota.plan_type,
                    is_valid_for_cli: isValid,
                    credits_balance: acc.cached_quota.credits_balance,
                    has_credits: acc.cached_quota.has_credits,
                    reset_credits: acc.cached_quota.reset_credits,
                    spark: acc.cached_quota.spark,
                    luna_reserve: acc.cached_quota.luna_reserve,
                };
                if (!isValid) initialInvalids.add(acc.id);
            }
        });
        setUsageMap(prev => {
            const next = { ...prev };
            for (const [id, cached] of Object.entries(initialUsage)) {
                const previous = next[id];
                next[id] = {
                    ...previous,
                    ...cached,
                    // 旧版 Server/缓存没有这两个字段，不要用 undefined 抹掉
                    // 本机刚刚通过 /wham/usage 查到的余额。
                    credits_balance: cached.credits_balance !== undefined
                        ? cached.credits_balance
                        : previous?.credits_balance,
                    has_credits: cached.has_credits !== undefined
                        ? cached.has_credits
                        : previous?.has_credits,
                };
            }
            return next;
        });
        setRelayUsageMap(prev => ({ ...prev, ...initialRelayUsage }));
        setInvalidIds(initialInvalids);
        setBannedIds(initialBanned);
    }, [accounts]);

    // 自动 reset 后重拉：cached 数据老于 reset_at 时窗口已经重置但缓存还是旧的 0%，
    // 触发一次 refresh。
    // - 冷却 90s：足够让上一轮 invoke 完成且 accounts prop 拿到新 cached_quota；
    //   失败的话 90s 后自动重试，最多 90s/次的开销可以接受
    // - 跳过 refreshingIds 里在飞的，避免叠加
    // - is_token_invalid/banned/logged_out 由 backend 持久化，前端尊重
    const handleRefreshOneRef = useRef<(id: string) => Promise<void>>(async () => {});
    const autoRefreshTsRef = useRef<Map<string, number>>(new Map());
    const refreshingIdsRef = useRef<Set<string>>(new Set());
    refreshingIdsRef.current = refreshingIds;
    useEffect(() => {
        const COOLDOWN_MS = 90 * 1000;
        const AUTO_CONCURRENCY = 4;

        const scan = () => {
            const nowMs = Date.now();
            const stale: string[] = [];
            const reasons: Record<string, string> = {};
            for (const acc of accounts) {
                if (effectiveKind(acc) !== 'chatgpt_oauth') continue;
                if (acc.is_banned || acc.is_token_invalid || acc.is_logged_out) continue;
                const cq = acc.cached_quota;
                if (!cq) continue;
                const updatedAtMs = cq.updated_at ? new Date(cq.updated_at).getTime() : 0;
                const fiveResetMs = (cq.five_hour_reset_at ?? 0) * 1000;
                const weeklyResetMs = (cq.weekly_reset_at ?? 0) * 1000;
                const needs5h = fiveResetMs > 0 && fiveResetMs <= nowMs && updatedAtMs < fiveResetMs;
                const needsWk = weeklyResetMs > 0 && weeklyResetMs <= nowMs && updatedAtMs < weeklyResetMs;
                if (!needs5h && !needsWk) continue;
                if (refreshingIdsRef.current.has(acc.id)) continue;
                const last = autoRefreshTsRef.current.get(acc.id) ?? 0;
                if (nowMs - last < COOLDOWN_MS) continue;
                autoRefreshTsRef.current.set(acc.id, nowMs);
                stale.push(acc.id);
                reasons[acc.id] = needs5h ? '5H' : 'weekly';
            }
            if (stale.length === 0) return;
            console.log(`[AutoRefresh] 触发 ${stale.length} 个账号 reset 后自动刷新:`,
                stale.map(id => `${accounts.find(a => a.id === id)?.name}(${reasons[id]})`).join(', '));
            let cursor = 0;
            const worker = async () => {
                while (cursor < stale.length) {
                    const i = cursor++;
                    await handleRefreshOneRef.current(stale[i]).catch((e) => {
                        console.warn(`[AutoRefresh] ${stale[i]} 刷新失败:`, e);
                    });
                }
            };
            for (let i = 0; i < Math.min(AUTO_CONCURRENCY, stale.length); i++) worker();
        };

        scan();
        const t = setInterval(scan, 30_000);
        return () => clearInterval(t);
    }, [accounts]);

    // 刷新额度、切换、保活等操作会让列表重渲染，期间页面高度短暂变化时浏览器会把滚动位置夹回顶部。
    // 只记住用户亲手滚到的位置（滚轮 / 触控 / 键盘 / 拖滚动条），渲染后若被意外改动就滚回去。
    const userScrollUntilRef = useRef(0);
    const savedScrollYRef = useRef(0);
    useEffect(() => {
        const markUser = () => { userScrollUntilRef.current = Date.now() + 1000; };
        const onPointerDown = (e: PointerEvent) => { if (e.target === document.documentElement) markUser(); };
        const onKeyDown = (e: KeyboardEvent) => {
            if (['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', ' '].includes(e.key)) markUser();
        };
        const onScroll = () => {
            if (Date.now() < userScrollUntilRef.current) {
                savedScrollYRef.current = window.scrollY;
            } else if (savedScrollYRef.current > 0 && Math.abs(window.scrollY - savedScrollYRef.current) > 2) {
                const y = savedScrollYRef.current;
                requestAnimationFrame(() => { if (Date.now() >= userScrollUntilRef.current) window.scrollTo(0, y); });
            }
        };
        window.addEventListener('wheel', markUser, { passive: true });
        window.addEventListener('touchmove', markUser, { passive: true });
        window.addEventListener('pointerdown', onPointerDown, { passive: true });
        window.addEventListener('keydown', onKeyDown);
        window.addEventListener('scroll', onScroll, { passive: true });
        return () => {
            window.removeEventListener('wheel', markUser);
            window.removeEventListener('touchmove', markUser);
            window.removeEventListener('pointerdown', onPointerDown);
            window.removeEventListener('keydown', onKeyDown);
            window.removeEventListener('scroll', onScroll);
        };
    }, []);

    // 搜索与过滤逻辑
    const filteredAccounts = useMemo(() => {
        let result = searchQuery
            ? accounts.filter(a => a.name.toLowerCase().includes(searchQuery.toLowerCase()))
            : accounts;

        if (filter !== 'all') {
            result = result.filter(a => {
                // Relay 类账号现在按 relay_category 分流
                const isRelay = effectiveKind(a) === 'relay';
                if (filter === 'relay') return isRelay && (a.relay_category ?? 'aggregator') === 'aggregator';
                if (filter === 'coding_plan') return isRelay && a.relay_category === 'coding_plan';
                if (filter === 'third_party') return isRelay && a.relay_category === 'third_party';
                if (isRelay) return false; // 其它 plan 过滤胶囊只看订阅类
                if (filter === 'google') return effectiveKind(a) === 'antigravity_oauth';
                // Sub = 所有 ChatGPT 订阅号（不含 Relay / OpenAI Key）
                if (filter === 'sub') return effectiveKind(a) === 'chatgpt_oauth';
                const type = usageMap[a.id]?.plan_type?.toLowerCase() || '';
                if (filter === 'pro') return type.includes('pro');
                if (filter === 'plus') return type.includes('plus');
                if (filter === 'team') return type.includes('team');
                if (filter === 'free') return type && !type.includes('pro') && !type.includes('plus') && !type.includes('team');
                return true;
            });
        }
        return result;
    }, [accounts, searchQuery, filter, usageMap]);
    // 切换筛选 / 搜索时本来就该回到顶部，先清掉记住的位置（须在下面的恢复之前执行）。
    useLayoutEffect(() => { savedScrollYRef.current = 0; }, [searchQuery, filter]);
    useLayoutEffect(() => {
        const y = savedScrollYRef.current;
        if (y > 0 && Date.now() >= userScrollUntilRef.current && Math.abs(window.scrollY - y) > 2) {
            window.scrollTo(0, y);
        }
    });

    const filterCounts = useMemo(() => {
        const counts = { all: accounts.length, sub: 0, google: 0, pro: 0, plus: 0, team: 0, free: 0, relay: 0, coding_plan: 0, third_party: 0 };
        accounts.forEach(a => {
            const kind = effectiveKind(a);
            if (kind === 'relay') {
                const cat = a.relay_category ?? 'aggregator';
                if (cat === 'coding_plan') counts.coding_plan++;
                else if (cat === 'third_party') counts.third_party++;
                else counts.relay++;
                return;
            }
            if (kind === 'antigravity_oauth') {
                counts.google++;
                return;
            }
            // Sub = ChatGPT 订阅类（所有 plan tier 合在一起）
            if (kind === 'chatgpt_oauth') counts.sub++;
            const type = usageMap[a.id]?.plan_type?.toLowerCase() || '';
            if (type.includes('pro')) counts.pro++;
            else if (type.includes('plus')) counts.plus++;
            else if (type.includes('team')) counts.team++;
            else if (type) counts.free++;
        });
        return counts;
    }, [accounts, usageMap]);

    // 辅助工具函数
    const formatDate = (val?: string | Date | null) => {
        if (!val) return '-';
        const d = typeof val === 'string' ? new Date(val) : val;
        return isNaN(d.getTime()) ? '-' : d.toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' });
    };

    const parseDuration = (str?: string) => {
        if (!str || str === '未知' || str === 'N/A') return { text: 'N/A', hours: 999 };
        if (str === '即将重置') return { text: '重置中', hours: 0 };
        const matches = { d: str.match(/(\d+)天/), h: str.match(/(\d+)小时/), m: str.match(/(\d+)分钟/) };
        const d = parseInt(matches.d?.[1] || '0'), h = parseInt(matches.h?.[1] || '0'), m = parseInt(matches.m?.[1] || '0');
        const totalH = d * 24 + h + m / 60;
        const compact = d > 0 ? `${d}天 ${h}时` : h > 0 ? `${h}时 ${m}分` : `${m}分`;
        return { text: compact || 'N/A', hours: totalH };
    };

    const getStatusInfo = (account: Account) => {
        const isCurrent = account.id === currentId;
        const err = account.keepalive?.last_error;
        const isPermanent = err?.toLowerCase().match(/invalidated|expired|invalid_refresh_token|invalid_grant/);

        if (isPermanent) return { text: '过期', warn: true };
        if (isCurrent) return { text: '当前账号', warn: false };
        return { text: err ? '重试中' : '正常', warn: !!err };
    };

    const handlePushToServer = async (id: string, name: string) => {
        setPushingIds(prev => new Set(prev).add(id));
        try {
            const r = await invoke<{ ok: boolean; id: string; upserted: string; quota_refreshed?: boolean }>(
                'remote_push_account',
                { id }
            );
            const actionText =
                r.upserted === 'created' ? '新增'
                : r.upserted === 'merged' ? '合并到同邮箱旧账号'
                : '更新';
            const quotaText = r.quota_refreshed ? '，已刷新额度' : '';
            setPushToast({ type: 'success', text: `${name} 推送 Server 成功（${actionText}${quotaText}）` });
        } catch (e) {
            setPushToast({ type: 'error', text: `${name} 推送失败: ${e}` });
        } finally {
            setPushingIds(prev => { const n = new Set(prev); n.delete(id); return n; });
            setTimeout(() => setPushToast(null), 4000);
        }
    };

    const handleSwitchAntigravity = async (id: string, name: string) => {
        if (switchingIds.has(id)) return;
        setSwitchingIds(prev => new Set(prev).add(id));
        try {
            await invoke('switch_antigravity_account', { id });
            onRefreshComplete?.();
            setPushToast({ type: 'success', text: `Google 当前账号已切换为 ${name}` });
        } catch (error) {
            setPushToast({ type: 'error', text: `Google 切号失败：${String(error)}` });
        } finally {
            setSwitchingIds(prev => {
                const next = new Set(prev);
                next.delete(id);
                return next;
            });
            setTimeout(() => setPushToast(null), 4000);
        }
    };

    const handleSwitchRelayModel = async (id: string, name: string) => {
        if(switchingIds.has(id))return;
        setSwitchingIds(prev=>new Set(prev).add(id));
        try {
            await invoke('switch_relay_model_account',{id,model:null});
            onRefreshComplete?.();
            setPushToast({type:'success',text:`已将 ${name} 设为其模型的当前账号（Codex / Google 不变）`});
        }catch(error){setPushToast({type:'error',text:`模型切号失败：${String(error)}`});}
        finally{setSwitchingIds(prev=>{const next=new Set(prev);next.delete(id);return next;});setTimeout(()=>setPushToast(null),4000);}
    };

    // 把 Tauri/后端原始报错翻译成人能看懂的一句话。
    const humanizeRefreshError = (raw: string): string => {
        const s = raw.toLowerCase();
        if (s.includes('account_banned')) return '账号已被封禁';
        if (s.includes('token_invalid')) return 'Token 已失效，需要重新登录';
        if (s.includes('account_logged_out')) return '登录已失效：refresh_token 已过期或被撤销，请重新登录';
        if (s.includes('token_refresh_transient')) return '刷新失败：网络或服务暂时异常，未判定账号失效';
        if (s.includes('timeout') || s.includes('timed out')) return '请求超时（OpenAI 端慢/被节流）';
        if (s.includes('网络请求失败') || s.includes('network')) return '网络请求失败，检查代理/网络';
        if (s.includes('刷新令牌') || s.includes('refresh')) return 'refresh_token 刷新失败';
        if (s.includes('relay_account')) return '中转账号请用「中转余额刷新」';
        if (raw.length > 160) return raw.slice(0, 160) + '…';
        return raw;
    };

    // 交互处理
    const handleRefreshOne = async (id: string) => {
        setRefreshingIds(prev => new Set(prev).add(id));
        const acc = accounts.find(a => a.id === id);
        const accName = acc?.name ?? id;
        try {
            if (acc && effectiveKind(acc) === 'antigravity_oauth') {
                await invoke<Record<string, AntigravityModelQuota>>('refresh_antigravity_quota', { id });
                await onRefreshComplete?.();
                return;
            }
            // Relay 账号走专属 fetcher（不查 OpenAI usage）
            if (acc && effectiveKind(acc) === 'relay') {
                const cache = await invoke<RelayUsageCache>('refresh_relay_usage', { id });
                setRelayUsageMap(prev => ({ ...prev, [id]: cache }));
                onRefreshComplete?.();
                return;
            }
            const cmd = settings.remote_mode === 'client'
                ? 'remote_refresh_account_quota'
                : 'get_quota_by_id';
            const usage = await invoke<UsageData>(cmd, { id });
            setUsageMap(prev => ({ ...prev, [id]: usage }));
            setInvalidIds(prev => {
                const next = new Set(prev);
                usage.is_valid_for_cli ? next.delete(id) : next.add(id);
                return next;
            });
            onRefreshComplete?.();
        } catch (err) {
            const errMsg = String(err);
            // 仍然按错误类型标 UI 状态
            if (errMsg.includes('ACCOUNT_BANNED')) {
                setBannedIds(prev => new Set(prev).add(id));
                setInvalidIds(prev => new Set(prev).add(id));
            } else if (errMsg.includes('TOKEN_INVALID')) {
                setInvalidIds(prev => new Set(prev).add(id));
            }
            // 后端已持久化的需重登状态需要重新读取账号列表，避免只显示 toast。
            if (errMsg.includes('ACCOUNT_LOGGED_OUT')) {
                onRefreshComplete?.();
            }
            // 把错误 tip 出来，不再静默失败
            setPushToast({
                type: 'error',
                text: `${accName} 刷新失败：${acc && effectiveKind(acc) === 'antigravity_oauth' ? errMsg : humanizeRefreshError(errMsg)}`,
            });
            setTimeout(() => setPushToast(null), 6000);
        } finally {
            setRefreshingIds(prev => { const n = new Set(prev); n.delete(id); return n; });
        }
    };

    // 把最新的 handleRefreshOne 挂到 ref，让上面 reset 后自动刷新的 effect
    // 不必把它放进依赖里反复重建。
    handleRefreshOneRef.current = handleRefreshOne;

    // The local AGY bridge exposes its quota through /v1/usage. Refresh it on
    // first appearance so the Relay row shows real 5H/7D progress bars instead
    // of the empty placeholder; other Relay providers remain manual-refresh.
    useEffect(() => {
        const agy = accounts.filter(acc => effectiveKind(acc) === 'relay'
            && /^(https?:\/\/)?(127\.0\.0\.1|localhost):28100\/v1\/?$/i.test(acc.relay_base_url || '')
            && !relayUsageMap[acc.id]);
        for (const account of agy) void handleRefreshOne(account.id);
        // The dependency is intentionally accounts: relayUsageMap changes as a
        // result of this effect and must not start a second request loop.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [accounts]);

    const handleSaveUsageCookie = async () => {
        if (!cookieEditor) return;
        setSavingCookie(true);
        try {
            await invoke('update_relay_usage_cookie', {
                id: cookieEditor.id,
                usageCookie: cookieEditor.value.trim() || null,
            });
            setRelayUsageMap(prev => {
                const next = { ...prev };
                delete next[cookieEditor.id];
                return next;
            });
            const id = cookieEditor.id;
            setCookieEditor(null);
            await handleRefreshOne(id);
        } catch (e) {
            setPushToast({ type: 'error', text: `保存额度凭证失败: ${e}` });
            setTimeout(() => setPushToast(null), 4000);
        } finally {
            setSavingCookie(false);
        }
    };

    /// Relay 余额展示：
    /// - unit 是 `%` → 进度条 mini-card（GLM 这种百分比模型）
    /// - 其它（USD/CNY 等金额） → 纯文本 mini-card（unity2 等返回金额的）
    const RelayQuotaItem = ({ account, cache }: { account: Account; cache: RelayUsageCache | undefined }) => {
        const isQuotaCookieRelay = [
            account.relay_usage_preset,
            account.relay_base_url,
            account.relay_homepage,
            account.name,
        ].some(v => {
            const value = (v ?? '').toLowerCase();
            return value.includes('mimo') || value.includes('xiaomimimo') || value.includes('stepfun_plan');
        });
        const canEditCookie = isQuotaCookieRelay;
        const openCookieEditor = () => {
            if (!canEditCookie) return;
            setCookieEditor({
                id: account.id,
                name: account.name,
                value: account.relay_usage_cookie ?? '',
            });
        };
        const editableProps = canEditCookie
            ? {
                role: 'button',
                tabIndex: 0,
                title: '点击修改额度查询凭证',
                onClick: openCookieEditor,
                onKeyDown: (e: React.KeyboardEvent<HTMLDivElement>) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault();
                        openCookieEditor();
                    }
                },
            }
            : {};
        if (!cache) {
            return (
                <div className="quota-grid" {...editableProps}>
                    <QuotaItem label="Token 配额" percentage={undefined} reset={undefined} />
                </div>
            );
        }
        if (cache.windows?.length) return <RelayQuotaWindows cache={cache} onlyGemini={/28100/.test(account.relay_base_url || '')} />;
        const unit = cache.unit ?? '';
        const isPercent = unit === '%' || unit.includes('%');
        if (isPercent) {
            return (
                <div className="quota-grid" {...editableProps}>
                    <QuotaItem
                        label="Token 配额"
                        percentage={cache.remaining}
                        reset={cache.next_reset_at ? '' : undefined}
                        resetAt={cache.next_reset_at ?? undefined}
                    />
                </div>
            );
        }
        // 金额型：mini-card 风格但中间是数字+单位
        const tone = cache.is_active ? 'green' : 'red';
        return (
            <div className="quota-grid" {...editableProps}>
                <div className="quota-mini-card">
                    <div className={`quota-mini-bg ${tone}`} style={{ width: '100%' }} />
                    <div className="quota-mini-content">
                        <span className="quota-label">余额</span>
                        <span className={`quota-percent ${tone}`}>
                            {cache.remaining.toFixed(2)} {unit}
                        </span>
                    </div>
                </div>
            </div>
        );
    };

    const [imageQuotas, setImageQuotas] = useState<Record<string, ImageQuotaObservation>>({});
    useEffect(() => {
        let disposed = false;
        const refresh = async () => {
            try {
                const result = await invoke<{ accounts: Record<string, ImageQuotaObservation> }>('get_image_quotas');
                if (!disposed) setImageQuotas(result.accounts ?? {});
            } catch { /* Keep the last observed image state on temporary Server errors. */ }
        };
        void refresh();
        const timer = window.setInterval(() => { void refresh(); }, 15000);
        return () => { disposed = true; window.clearInterval(timer); };
    }, []);

    const QuotaItem = ({ label, percentage, reset, resetAt }: { label: string, percentage: number | undefined, reset: string | undefined, resetAt?: number }) => {
        const countdown = useShortCountdown(resetAt);
        if (percentage === undefined) return (
            <div className="quota-mini-card empty">
                <span className="quota-label">{label}</span>
                <span className="quota-empty">-</span>
            </div>
        );
        const { text, hours } = parseDuration(reset);
        const displayTime = countdown || text;
        const color = percentage > 50 ? 'green' : percentage > 20 ? 'orange' : 'red';
        const timeColor = hours < 1 ? 'success' : hours < 6 ? 'warning' : 'neutral';

        return (
            <div className="quota-mini-card">
                <div className={`quota-mini-bg ${color}`} style={{ width: `${percentage}%` }} />
                <div className="quota-mini-content">
                    <span className="quota-label">{label}</span>
                    <div className={`quota-time ${timeColor}`}>
                        <Clock className="icon-tiny" />
                        <span>{displayTime}</span>
                    </div>
                    <span className={`quota-percent ${color}`}>{Math.round(percentage)}%</span>
                </div>
            </div>
        );
    };

    const CreditsQuotaItem = ({ balance }: { balance?: number | null }) => {
        const knownBalance = typeof balance === 'number' && Number.isFinite(balance);
        // Credits 为 0 时不占用额度列空间；只有明确有可消费余额才展示。
        if (!knownBalance || balance <= 0) return null;
        const value = balance.toLocaleString(undefined, { maximumFractionDigits: 2 });
        const tone = 'green';
        return (
            <div
                className={`quota-mini-card credits ${tone}`}
                aria-label={`额度余额 ${value}`}
                title={knownBalance ? '来自 /wham/usage 的 credits.balance' : '请刷新该账号额度以查询 credits.balance'}
            >
                <div className="quota-mini-content">
                    <span className={`quota-credits-value ${tone}`}>{value}</span>
                </div>
            </div>
        );
    };

    return (
        <div className="account-list-container">
            <div className="account-list-toolbar">
                <div className="search-box">
                    <span className="search-icon">🔍</span>
                    <input type="text" placeholder="搜索邮箱..." value={searchQuery} onChange={e => setSearchQuery(e.target.value)} />
                </div>
                <div className="filter-group">
                    {(['all', 'sub', 'google', 'pro', 'plus', 'team', 'free', 'relay', 'coding_plan', 'third_party'] as const).map(t => {
                        const isRelayLike = t === 'relay' || t === 'coding_plan' || t === 'third_party';
                        const isSubGroup = t === 'sub';
                        const label = t === 'all' ? 'ALL'
                            : t === 'sub' ? 'Sub'
                            : t === 'google' ? 'Google'
                            : t === 'coding_plan' ? 'Plan'
                            : t === 'third_party' ? '三方'
                            : t === 'relay' ? '中转'
                            : t.toUpperCase();
                        return (
                            <button
                                key={t}
                                className={`filter-btn filter-btn-compact ${isRelayLike ? 'filter-btn--relay' : ''} ${isSubGroup ? 'filter-btn--sub' : ''} ${filter === t ? 'active' : ''}`}
                                onClick={() => setFilter(t)}
                            >
                                {label}<span className="filter-count">{filterCounts[t]}</span>
                            </button>
                        );
                    })}
                </div>
                <div className="toolbar-spacer" />
                <div className="toolbar-actions">
                    <button
                        className={`toolbar-icon-btn ${isMacOS && autoReload ? 'active-reload' : ''}`}
                        onClick={() => setAutoReload(!autoReload)}
                        disabled={!isMacOS}
                        aria-pressed={isMacOS && autoReload}
                        title={!isMacOS ? 'IDE 自动重载仅支持 macOS，请手动重载 IDE' : autoReload ? '关闭自动重载 IDE' : '开启自动重载 IDE'}
                    >
                        <Zap size={16} fill={isMacOS && autoReload ? "currentColor" : "none"} />
                    </button>
                    {onAddAccount && (
                        <button
                            className="toolbar-icon-btn toolbar-icon-btn-primary"
                            onClick={onAddAccount}
                            title="登录账号 (OpenAI / Google / 导入)"
                        >
                            <Plus size={16} />
                        </button>
                    )}
                    {onAddRelay && (
                        <button
                            className="toolbar-icon-btn toolbar-icon-btn-relay"
                            onClick={onAddRelay}
                            title="添加中转 (Coding Plan / 通用 Responses 中转)"
                        >
                            <Plus size={16} />
                        </button>
                    )}
                    {onRefreshUsage && (
                        <button
                            className="toolbar-icon-btn toolbar-icon-btn-accent"
                            onClick={onRefreshUsage}
                            disabled={usageLoading}
                            title="刷新 Codex 当前账号额度"
                        >
                            <Gauge className={usageLoading ? 'spinning' : ''} size={16} />
                        </button>
                    )}
                    <button
                        className="btn-refresh"
                        style={{ width: 'auto', padding: '0 10px', fontSize: 12, gap: 4 }}
                        title="按 Chrome Profile Manager 邮箱对齐出口节点，未命中的保持默认 Clash Verge ChatGPT 节点"
                        disabled={syncingCpm}
                        onClick={() => void handleSyncCpmProxies()}
                    >
                        {syncingCpm ? '对齐中...' : '🌐 对齐 CPM'}
                    </button>
                    <button className="btn-refresh" title="刷新当前列表额度" aria-label="刷新当前列表额度" disabled={isRefreshingAll} onClick={() => {
                        // 之前是 Promise.all 一把梭 — N 个账号同时打 OpenAI usage，
                        // 一旦边缘节流单个账号要 10s+，整批的尾延迟会跟着慢账号走。
                        // 改成并发上限 6 的滑动窗口：快账号先回，慢账号自然排队，
                        // 既不雷霆万钧也不串行。
                        const CONCURRENCY = 6;
                        const ids = filteredAccounts.map(a => a.id);
                        setIsRefreshingAll(true);
                        let cursor = 0;
                        const worker = async () => {
                            while (cursor < ids.length) {
                                const i = cursor++;
                                await handleRefreshOne(ids[i]);
                            }
                        };
                        const workers = Array.from({ length: Math.min(CONCURRENCY, ids.length) }, worker);
                        Promise.all(workers).finally(() => setIsRefreshingAll(false));
                    }}>
                        <RefreshCw className={isRefreshingAll ? 'spinning' : ''} size={16} />
                    </button>
                </div>
            </div>

            <div className="account-table-scroll">
                <div className="account-table-header">
                    <div className="col-checkbox">
                        <input type="checkbox" className="custom-checkbox" checked={filteredAccounts.length > 0 && filteredAccounts.every(a => selectedIds.has(a.id))} onChange={() => { const s = new Set(selectedIds); filteredAccounts.every(a => s.has(a.id)) ? filteredAccounts.forEach(a => s.delete(a.id)) : filteredAccounts.forEach(a => s.add(a.id)); setSelectedIds(s); }} />
                    </div>
                    <div className="col-drag"></div>
                    <div className="col-email">账号信息</div>
                    <div className="col-quota-merged">配额状态</div>
                    <div className="col-time">同步/保活</div>
                    <div className="col-actions">操作</div>
                </div>

                <div className="account-table-body">
                    {filteredAccounts.map(acc => {
                        const usage = usageMap[acc.id];
                        const kind = effectiveKind(acc);
                        // 被限流 = 任一额度桶（5H / 周 / Spark）剩余为 0，上游已 429 拒绝请求。
                        // 这一刻消耗一次主动重置回收最大（把 0% 的窗口拉回满）。
                        const rateLimited = !!usage && (
                            usage.five_hour_left === 0 ||
                            usage.weekly_left === 0 ||
                            (!!usage.spark && (usage.spark.five_hour_left === 0 || usage.spark.weekly_left === 0))
                        );
                        const isCurrent = acc.id === currentId;
                        const relayCurrent = relayCurrentState(acc,settings.current_relay_accounts);
                        const isModelRelay = relayCurrent.models.length>0;
                        const isAntigravityCurrent = kind === 'antigravity_oauth'
                            && settings.current_antigravity_account_id === acc.id;
                        const status = isAntigravityCurrent
                            ? { text: 'Google 当前', warn: false }
                            : relayCurrent.isCurrent ? {text:relayCurrent.label,warn:false} : getStatusInfo(acc);
                        const err = acc.keepalive?.last_error;
                        const isPermanentError = err?.toLowerCase().match(/invalidated|expired|invalid_refresh_token|invalid_grant/);
                        const isInvalid = invalidIds.has(acc.id) || !!isPermanentError || acc.is_token_invalid || acc.is_logged_out;
                        const isBanned = bannedIds.has(acc.id);
                        const isLoggedOut = acc.is_logged_out;
                        const isRefreshing = refreshingIds.has(acc.id);
                        const expiry = accountExpiryInfo(acc.account_expires_at);
                        const priming = acc.window_priming;
                        const primeMode = primingWindowKind(acc);
                        const primingEnabled = priming?.configured
                            ? (primeMode === 'weekly'
                                ? priming?.weekly_enabled
                                : priming?.five_hour_enabled)
                            : true;
                        const primingLabel = primeMode === 'weekly' ? '7D' : '5H';

                        return (
                            <div key={acc.id} className={`account-row ${isCurrent || isAntigravityCurrent || relayCurrent.isCurrent ? 'current' : ''} ${selectedIds.has(acc.id) ? 'selected' : ''} ${isBanned ? 'banned' : isLoggedOut ? 'logged-out' : isInvalid ? 'expired' : acc.model_integrity?.status === 'downgraded' ? 'downgraded' : ''}`}>
                                <div className="col-checkbox">
                                    <input type="checkbox" className="custom-checkbox" checked={selectedIds.has(acc.id)} onChange={() => { const s = new Set(selectedIds); s.has(acc.id) ? s.delete(acc.id) : s.add(acc.id); setSelectedIds(s); }} />
                                </div>
                                <div className="col-drag"><span className="drag-handle">⋮⋮</span></div>
                                <div className="col-email" title="点击复制账号">
                                    {(() => {
                                        const isRelay = effectiveKind(acc) === 'relay';
                                        const isMiMoRelay = [
                                            acc.relay_usage_preset,
                                            acc.relay_base_url,
                                            acc.relay_homepage,
                                            acc.name,
                                        ].some(v => (v ?? '').toLowerCase().includes('mimo') || (v ?? '').toLowerCase().includes('xiaomimimo'));
                                        const link = isRelay
                                            ? (isMiMoRelay
                                                ? 'https://platform.xiaomimimo.com/console/plan-manage'
                                                : (acc.relay_homepage || acc.relay_base_url || ''))
                                            : '';
                                        const onNameClick = (e: React.MouseEvent) => {
                                            // Relay：点击账号名打开主页/base_url；其它：复制
                                            if (isRelay && link) {
                                                e.stopPropagation();
                                                openUrl(link).catch((err) => {
                                                    console.error('openUrl failed:', err);
                                                });
                                            } else {
                                                handleCopy(acc.id, acc.name);
                                            }
                                        };
                                        return (
                                            <span
                                                translate="no"
                                                className={isRelay ? 'email-text relay-name-link' : 'email-text'}
                                                onClick={onNameClick}
                                                title={isRelay && link ? `点击打开 ${link}` : undefined}
                                            >
                                                {acc.name}
                                            </span>
                                        );
                                    })()}
                                    <div className="badges" style={{ display: 'flex', gap: '4px', marginLeft: '8px', flexWrap: 'wrap' }}>
                                        {(() => {
                                            const k = effectiveKind(acc);
                                            if (k === 'antigravity_oauth' && isAntigravityCurrent) return null;
                                            const meta = k === 'relay' ? relayCategoryBadge(acc) : KIND_BADGE[k];
                                            return <span className={meta.className}>{meta.label}</span>;
                                        })()}
                                        {copiedId === acc.id && <span className="badge copy-success">已复制</span>}
                                        {isCurrent && !isModelRelay && <span className="badge current">当前</span>}
                                        {settings.priority_account_id === acc.id && <span className="badge current">优先使用</span>}
                                        {relayCurrent.isCurrent && <span className="badge current" title={`当前模型：${relayCurrent.active.join('、')}`}>{relayCurrent.label}</span>}
                                        {isAntigravityCurrent && <span className="badge current">Google 当前</span>}
                                        {kind === 'antigravity_oauth' && (() => {
                                            const tier = antigravityTier(acc);
                                            return <span className={tier.className}>{tier.label}</span>;
                                        })()}
                                        {acc.is_session_anchor && (
                                            <span
                                                className="badge anchor"
                                                title="手机锚：磁盘 ~/.codex/auth.json 永远跟随此号，Codex.app 手机远程连接绑定此号；切到其他号时 disk 不动、proxy 出口照切"
                                            >📱 手机锚</span>
                                        )}
                                        {isBanned ? <span className="badge banned" title="该账号已被 OpenAI 封禁">封号</span> : isLoggedOut ? <span className="badge logged-out" title="登录已失效，可能是 refresh_token 过期、被撤销或会话在其他设备结束">需重新登录</span> : isInvalid && <span className="badge expired" title="该账号 Token 已过期或失效">过期</span>}
                                        {!isBanned && (isLoggedOut || isInvalid) && kind === 'chatgpt_oauth' && onReauthAccount && (
                                            <button
                                                type="button"
                                                className="badge reauth"
                                                onClick={e => { e.stopPropagation(); onReauthAccount(acc); }}
                                                title={`打开授权窗口重新登录这个号${acc.proxy_node ? `，已预选它的节点 ${acc.proxy_node}` : ''}；令牌写回原账号，设置不变`}
                                            >🔑 重新授权</button>
                                        )}
                                        {kind === 'chatgpt_oauth' && (acc.empty_response_streak ?? 0) >= 1 && (() => {
                                            const streak = acc.empty_response_streak ?? 0;
                                            const at = acc.last_empty_response_at
                                                ? new Date(acc.last_empty_response_at * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
                                                : '';
                                            const isHighRisk = streak >= 2;
                                            return (
                                                <span
                                                    className="badge"
                                                    style={{
                                                        background: isHighRisk ? 'rgba(239, 68, 68, 0.22)' : 'rgba(245, 158, 11, 0.22)',
                                                        color: isHighRisk ? '#fca5a5' : '#fcd34d',
                                                        border: isHighRisk ? '1px solid rgba(239, 68, 68, 0.55)' : '1px solid rgba(245, 158, 11, 0.55)',
                                                        fontWeight: 600,
                                                        textTransform: 'none',
                                                    }}
                                                    title={`被动监测到连续 ${streak} 次空响应（HTTP 200 但 0 输出）${at ? `，最近于 ${at}` : ''}；连续 2 次会自动关闭常规切号，收到正常回复后自动清除`}
                                                >{streak > 1 ? `🚫 疑似风控（空响应 ×${streak}）` : '🚫 疑似风控（空响应）'}</span>
                                            );
                                        })()}
                                        {kind === 'chatgpt_oauth' && acc.model_integrity && acc.model_integrity.status !== 'genuine' && (() => {
                                            const { status, model, checked_at, detail } = acc.model_integrity;
                                            const at = new Date(checked_at * 1000).toLocaleString([], { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' });
                                            return (
                                                <span
                                                    className={`badge model-integrity ${status}`}
                                                    title={`检测模型 ${model}，检测于 ${at}：${detail ?? ''}`}
                                                >{status === 'downgraded' ? '⛔ 模型已降级（luna）' : '⚠️ 疑似模型降级'}</span>
                                            );
                                        })()}
                                        {kind === 'chatgpt_oauth' && (acc.proxy_error_streak ?? 0) >= 1 && (() => {
                                            const streak = acc.proxy_error_streak ?? 0;
                                            const at = acc.last_proxy_error_at
                                                ? new Date(acc.last_proxy_error_at * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
                                                : '';
                                            const isHighRisk = streak >= 2;
                                            return (
                                                <span
                                                    className="badge"
                                                    style={{
                                                        background: isHighRisk ? 'rgba(239, 68, 68, 0.22)' : 'rgba(245, 158, 11, 0.22)',
                                                        color: isHighRisk ? '#fca5a5' : '#fcd34d',
                                                        border: isHighRisk ? '1px solid rgba(239, 68, 68, 0.55)' : '1px solid rgba(245, 158, 11, 0.55)',
                                                        fontWeight: 600,
                                                        textTransform: 'none',
                                                    }}
                                                    title={`出口节点${acc.proxy_node ? ` ${acc.proxy_node}` : ''} 连续 ${streak} 次连接失败${at ? `，最近于 ${at}` : ''}${acc.last_proxy_error ? `：${acc.last_proxy_error}` : ''}；更换节点或请求恢复后自动清除`}
                                                >{streak > 1 ? `🔌 节点不通（×${streak}）` : '🔌 节点不通'}</span>
                                            );
                                        })()}
                                        {kind === 'chatgpt_oauth' && acc.routing_override && (
                                            <span
                                                className="badge"
                                                style={{
                                                    background: 'rgba(59, 130, 246, 0.2)',
                                                    color: '#93c5fd',
                                                    border: '1px solid rgba(59, 130, 246, 0.5)',
                                                    textTransform: 'none',
                                                }}
                                                title={`已对该号自动附加路由覆盖头 x-openai-account-routing-override: ${acc.routing_override} 以绕过受限节点`}
                                            >🛡️ {acc.routing_override} 救援</span>
                                        )}
                                        {kind === 'chatgpt_oauth' && acc.proxy_node && (
                                            <span
                                                className="badge"
                                                style={{
                                                    background: 'rgba(16, 185, 129, 0.16)',
                                                    color: '#6ee7b7',
                                                    border: '1px solid rgba(16, 185, 129, 0.42)',
                                                    textTransform: 'none',
                                                }}
                                                title={`独立出口节点：${acc.proxy_node}（同邮箱账号共用此节点）`}
                                            >🌐 {acc.proxy_node}</span>
                                        )}
                                        {kind === 'chatgpt_oauth' && (acc.image_priority ?? 0) !== 0 && (
                                            <span
                                                className="badge"
                                                style={(acc.image_priority ?? 0) > 0 ? {
                                                    background: 'rgba(245, 158, 11, 0.2)',
                                                    color: '#fcd34d',
                                                    border: '1px solid rgba(245, 158, 11, 0.5)',
                                                    textTransform: 'none',
                                                } : {
                                                    background: 'rgba(148, 163, 184, 0.16)',
                                                    color: '#cbd5e1',
                                                    border: '1px solid rgba(148, 163, 184, 0.35)',
                                                    textTransform: 'none',
                                                }}
                                                title={(acc.image_priority ?? 0) > 0
                                                    ? `生图高优先级（+${acc.image_priority}）：先燃尽此号额度再消耗普通号`
                                                    : `生图低优先级（${acc.image_priority}）：仅在普通号忙或受限时启用`}
                                            >{(acc.image_priority ?? 0) >= 20 ? '⚡ 最高优先' : (acc.image_priority ?? 0) > 0 ? '🔥 优先燃尽' : '🌙 备用'}</span>
                                        )}
                                        {expiry.badge && <span className={`badge account-expiry ${expiry.tone}`} title={expiry.title}>📅 {expiry.badge}</span>}
                                        {usage?.plan_type && <span className="badge plan">{formatPlanLabel(usage.plan_type)}</span>}
                                        {kind === 'chatgpt_oauth' && (() => {
                                            const ws = teamWorkspace(acc.auth_json, usage?.plan_type ?? acc.cached_quota?.plan_type);
                                            if (!ws) return null;
                                            const wsName = acc.workspace_name
                                                ?? accounts.find(other => teamWorkspace(other.auth_json, other.cached_quota?.plan_type) === ws && other.workspace_name)?.workspace_name
                                                ?? null;
                                            const roleLabel = acc.workspace_role === 'account-owner'
                                                ? '组长'
                                                : acc.workspace_role === 'account-admin'
                                                    ? '管理员'
                                                    : acc.workspace_role === 'standard-user'
                                                        ? '组员'
                                                        : null;
                                            const hue = workspaceHue(ws);
                                            const display = wsName ?? `WS ${ws.slice(0, 8)}`;
                                            return (
                                                <span
                                                    className="badge workspace"
                                                    style={{ background: `hsl(${hue} 65% 90%)`, color: `hsl(${hue} 60% 28%)`, borderColor: `hsl(${hue} 50% 70%)`, textTransform: 'none' }}
                                                    title={wsName
                                                        ? `Team 工作区：${wsName}${roleLabel ? `（${roleLabel}）` : ''}｜ID: ${ws}`
                                                        : `Team 工作区 ID: ${ws}（刷新任意一个同组号配额即可自动显示 Team 名称）`}
                                                    data-workspace={ws}
                                                ><span translate="no">{display}</span>{acc.workspace_role === 'account-owner' ? ' · 组长' : ''}</span>
                                            );
                                        })()}
                                        {kind === 'chatgpt_oauth' && usage?.reset_credits == null && (
                                            <button type="button" className="badge reset-credits clickable"
                                                title="上游未返回重置次数，不代表次数已清空。点击查询银行明细。"
                                                onClick={() => openResetModal(acc.id, acc.name, null)}>
                                                🔄 次数未知
                                            </button>
                                        )}
                                        {usage?.reset_credits != null && usage.reset_credits > 0 && (
                                            <span
                                                className={`badge reset-credits clickable${rateLimited ? ' limited' : ''}`}
                                                title={rateLimited
                                                    ? '⚡ 当前已被限流（额度桶为 0）——现在用一次主动重置回收最大，点击查看明细'
                                                    : '点击查看所有主动重置次数（含各自到期时间），再消耗一次重置限额窗口'}
                                                onClick={() => openResetModal(acc.id, acc.name, usage.reset_credits ?? 0)}
                                                style={{ cursor: 'pointer' }}
                                            >{rateLimited ? '⚡' : ''}🔄 {usage.reset_credits}</span>
                                        )}
                                    </div>
                                </div>
                                <div className={`col-quota-merged ${kind === 'antigravity_oauth' ? 'google-quota-column' : ''}`}>
                                    {kind === 'chatgpt_oauth' && <div className="rotation-pools"
                                        title="控制自动切号候选，不中断已有会话；手动切换和显式绑定不受此开关限制。">
                                        <label><input type="checkbox" checked={acc.text_auto_switch_enabled !== false}
                                            disabled={rotationBusy.has(acc.id)} onChange={e => void setRotation(acc.id, 'text', e.target.checked)} />常规切号</label>
                                        <label><input type="checkbox" checked={acc.image_auto_switch_enabled !== false}
                                            disabled={rotationBusy.has(acc.id)} onChange={e => void setRotation(acc.id, 'image', e.target.checked)} />生图切号</label>
                                        {proxyNodes.length > 0 && (() => {
                                            const annualNodes = proxyNodes.filter(n => n.group === 'annual250');
                                            const otherNodes = proxyNodes.filter(n => n.group !== 'annual250');
                                            const missingBound = !!acc.proxy_node && !proxyNodes.some(n => n.name === acc.proxy_node);
                                            return (
                                                <select
                                                    aria-label="出口节点"
                                                    title="账号独立出口代理节点：修改后同邮箱下所有账号自动同步；留空默认走当前 Clash Verge ChatGPT 节点"
                                                    value={acc.proxy_node || ''}
                                                    disabled={proxyBusy.has(acc.id)}
                                                    onChange={e => void setProxyNode(acc.id, e.target.value || null)}
                                                    style={{
                                                        maxWidth: 165,
                                                        height: 22,
                                                        fontSize: 11,
                                                        padding: '0 6px',
                                                        borderRadius: 4,
                                                        background: 'var(--bg-secondary, rgba(255,255,255,0.06))',
                                                        color: 'var(--text-primary, inherit)',
                                                        border: '1px solid var(--border-color, rgba(255,255,255,0.14))',
                                                    }}
                                                >
                                                    <option value="">默认（Clash Verge · ChatGPT）</option>
                                                    {annualNodes.length > 0 && (
                                                        <optgroup label="250 年费节点">
                                                            {annualNodes.map(n => (
                                                                <option key={n.name} value={n.name}>{n.name} · :{n.port}</option>
                                                            ))}
                                                        </optgroup>
                                                    )}
                                                    {otherNodes.length > 0 && (
                                                        <optgroup label="CPM / 节点表">
                                                            {otherNodes.map(n => (
                                                                <option key={n.name} value={n.name}>{n.name} · :{n.port}</option>
                                                            ))}
                                                        </optgroup>
                                                    )}
                                                    {missingBound && (
                                                        <option value={acc.proxy_node!}>{acc.proxy_node}（未在节点表）</option>
                                                    )}
                                                </select>
                                            );
                                        })()}
                                        <select
                                            aria-label="生图优先级"
                                            title="生图调度优先级：优先燃尽（+10/+20）会最先跑满（单号5并发）并优先消耗完，适合当天可能被封的一次性 Plus 号"
                                            value={acc.image_priority ?? 0}
                                            disabled={priorityBusy.has(acc.id)}
                                            onChange={e => void setImagePriority(acc.id, Number(e.target.value))}
                                            style={{
                                                maxWidth: 112,
                                                height: 22,
                                                fontSize: 11,
                                                padding: '0 6px',
                                                borderRadius: 4,
                                                background: (acc.image_priority ?? 0) > 0
                                                    ? 'rgba(245, 158, 11, 0.18)'
                                                    : 'var(--bg-secondary, rgba(255,255,255,0.06))',
                                                color: (acc.image_priority ?? 0) > 0
                                                    ? '#fcd34d'
                                                    : 'var(--text-primary, inherit)',
                                                border: (acc.image_priority ?? 0) > 0
                                                    ? '1px solid rgba(245, 158, 11, 0.45)'
                                                    : '1px solid var(--border-color, rgba(255,255,255,0.14))',
                                            }}
                                        >
                                            <option value={0}>普通</option>
                                            <option value={10}>🔥 优先燃尽</option>
                                            <option value={20}>⚡ 最高优先</option>
                                            <option value={-10}>🌙 备用</option>
                                        </select>
                                        <select
                                            aria-label="生图并发上限"
                                            title="单号生图硬并发上限：同时在途请求绝不超过该值（低价区 Pro 建议限 1~2 并发防降权）"
                                            value={acc.image_max_concurrency ?? 0}
                                            disabled={priorityBusy.has(acc.id)}
                                            onChange={e => {
                                                const v = Number(e.target.value);
                                                void setImageMaxConcurrency(acc.id, v > 0 ? v : null);
                                            }}
                                            style={{
                                                maxWidth: 96,
                                                height: 22,
                                                fontSize: 11,
                                                padding: '0 6px',
                                                borderRadius: 4,
                                                background: (acc.image_max_concurrency ?? 0) > 0
                                                    ? 'rgba(59, 130, 246, 0.18)'
                                                    : 'var(--bg-secondary, rgba(255,255,255,0.06))',
                                                color: (acc.image_max_concurrency ?? 0) > 0
                                                    ? '#93c5fd'
                                                    : 'var(--text-primary, inherit)',
                                                border: (acc.image_max_concurrency ?? 0) > 0
                                                    ? '1px solid rgba(59, 130, 246, 0.45)'
                                                    : '1px solid var(--border-color, rgba(255,255,255,0.14))',
                                            }}
                                        >
                                            <option value={0}>并发: 默认</option>
                                            <option value={1}>🚦 限 1 并发</option>
                                            <option value={2}>🚦 限 2 并发</option>
                                            <option value={3}>🚦 限 3 并发</option>
                                            <option value={5}>🚦 限 5 并发</option>
                                        </select>
                                        <select
                                            aria-label="周限额保底"
                                            title="单号周限额保底：剩余周限额降到该比例及以下时，自动暂停该号生图和常规切号，把最后额度留给网页端正常使用"
                                            value={acc.min_weekly_left_pct ?? 0}
                                            disabled={priorityBusy.has(acc.id)}
                                            onChange={e => {
                                                const v = Number(e.target.value);
                                                void setMinWeeklyLeft(acc.id, v > 0 ? v : null);
                                            }}
                                            style={{
                                                maxWidth: 96,
                                                height: 22,
                                                fontSize: 11,
                                                padding: '0 6px',
                                                borderRadius: 4,
                                                background: (acc.min_weekly_left_pct ?? 0) > 0
                                                    ? 'rgba(16, 185, 129, 0.18)'
                                                    : 'var(--bg-secondary, rgba(255,255,255,0.06))',
                                                color: (acc.min_weekly_left_pct ?? 0) > 0
                                                    ? '#6ee7b7'
                                                    : 'var(--text-primary, inherit)',
                                                border: (acc.min_weekly_left_pct ?? 0) > 0
                                                    ? '1px solid rgba(16, 185, 129, 0.45)'
                                                    : '1px solid var(--border-color, rgba(255,255,255,0.14))',
                                            }}
                                        >
                                            <option value={0}>保底: 不留</option>
                                            <option value={5}>🛡️ 留 5%</option>
                                            <option value={10}>🛡️ 留 10%</option>
                                            <option value={15}>🛡️ 留 15%</option>
                                            <option value={20}>🛡️ 留 20%</option>
                                            <option value={30}>🛡️ 留 30%</option>
                                        </select>
                                    </div>}
                                    {effectiveKind(acc) === 'relay' ? (
                                        <>{<RelayQuotaItem account={acc} cache={relayUsageMap[acc.id]} />} {/28100/.test(acc.relay_base_url || '') && <AgyRelayModelQuotas cache={relayUsageMap[acc.id]} models={relayCurrent.models} />}</>
                                    ) : effectiveKind(acc) === 'antigravity_oauth' ? (
                                        <AntigravityQuota quotas={antigravityModelQuotas(acc)} />
                                    ) : usage ? (
                                        <div className="quota-grid">
                                            <QuotaItem label={usage.five_hour_label} percentage={usage.five_hour_left} reset={usage.five_hour_reset} resetAt={usage.five_hour_reset_at} />
                                            {usage.weekly_reset_at && (
                                                <QuotaItem label={usage.weekly_label} percentage={usage.weekly_left} reset={usage.weekly_reset} resetAt={usage.weekly_reset_at} />
                                            )}
                                            {usage.spark && (
                                                <>
                                                    <QuotaItem label="Spark 5H" percentage={usage.spark.five_hour_left} reset={usage.spark.five_hour_reset} resetAt={usage.spark.five_hour_reset_at} />
                                                    <QuotaItem label="Spark 周" percentage={usage.spark.weekly_left} reset={usage.spark.weekly_reset} resetAt={usage.spark.weekly_reset_at} />
                                                </>
                                            )}
                                            {usage.luna_reserve?.allowed && !usage.luna_reserve.limit_reached && (
                                                <QuotaItem
                                                    label="Luna Reserve"
                                                    percentage={Math.max(0, 100 - usage.luna_reserve.used_percent)}
                                                    reset=""
                                                    resetAt={usage.luna_reserve.reset_at ?? undefined}
                                                />
                                            )}
                                            {kind === 'chatgpt_oauth' && (
                                                <>
                                                    <CreditsQuotaItem balance={usage.credits_balance} />
                                                    <ImageQuotaItem
                                                        quota={imageQuotas[acc.id]}
                                                        fiveHourLeft={usage.five_hour_left}
                                                        fiveHourResetAt={usage.five_hour_reset_at ?? undefined}
                                                        weeklyLeft={usage.weekly_left}
                                                        fallbackEnabled={settings.image_responses_fallback_enabled ?? false}
                                                    />
                                                </>
                                            )}
                                        </div>
                                    ) : kind === 'chatgpt_oauth' ? (
                                        <div className="quota-grid">
                                            <CreditsQuotaItem />
                                            <ImageQuotaItem quota={imageQuotas[acc.id]} />
                                        </div>
                                    ) : <span className="quota-empty">未获取数据</span>}
                                </div>
                                <div className="col-time">
                                    <div className="time-item">
                                        <span className="time-label">保活:</span>
                                        <span className={`time-val ${status.warn ? 'warn' : ''}`}>{status.text}</span>
                                    </div>
                                    <div className="time-item refresh">
                                        <span className="time-label">刷新:</span>
                                        <span className="time-val">{formatDate(kind === 'antigravity_oauth' ? antigravityQuotaUpdatedAt(acc) : acc.cached_quota?.updated_at)}</span>
                                    </div>
                                    <div className="time-item account-expiry-row">
                                        <span className="time-label">到期:</span>
                                        <button
                                            className={`time-val account-expiry-value ${expiry.tone}`}
                                            title={expiry.title}
                                            onClick={() => {
                                                setExpiryError(null);
                                                setExpiryEditor({ id: acc.id, name: acc.name, value: acc.account_expires_at ?? '' });
                                            }}
                                        >{expiry.text}</button>
                                    </div>
                                    {effectiveKind(acc) !== 'relay' && effectiveKind(acc) !== 'antigravity_oauth' && (
                                        <div className="wakeup-row">
                                            <button
                                                className="wakeup-btn"
                                                onClick={() => handleLaunchCodex(acc.id, acc.name)}
                                                disabled={launchingIds.has(acc.id)}
                                                title='用该账号开一个真 codex 终端（隔离 + 走账号绑定的出口节点，节点不通则不启动），可发一句"你好"触发 referral 兑现'
                                            >
                                                {launchingIds.has(acc.id) ? '启动中…' : '🚀 启动 codex'}
                                            </button>
                                            {effectiveKind(acc) === 'chatgpt_oauth' && (
                                                <button
                                                    className={`wakeup-btn window-prime-btn ${primingEnabled ? 'active' : ''}`}
                                                    onClick={() => {
                                                        setPrimeError(null);
                                                        setPrimeEditor({
                                                            id: acc.id,
                                                            name: acc.name,
                                                            mode: primeMode,
                                                            fiveHour: primeMode === 'five_hour' ? (priming?.configured ? (priming?.five_hour_enabled ?? false) : true) : false,
                                                            weekly: primeMode === 'weekly' ? (priming?.configured ? (priming?.weekly_enabled ?? false) : true) : false,
                                                            lastAttempt: priming?.last_attempt_at,
                                                            lastSuccess: priming?.last_success_at,
                                                            lastError: priming?.last_error,
                                                        });
                                                    }}
                                                    title={priming?.last_error
                                                        ? `周期保鲜最近错误：${priming.last_error}`
                                                        : '周期保鲜会在额度窗口到点后自动发一次最小 Codex 请求'}
                                                >{primingEnabled ? `🌿 周期保鲜 · ${primingLabel}` : `🌿 保鲜已关 · ${primingLabel}`}</button>
                                            )}
                                        </div>
                                    )}
                                </div>
                                <div className="col-actions">
                                    {kind === 'chatgpt_oauth' && (
                                        <button
                                            className={`action-btn${settings.priority_account_id === acc.id ? ' priority-active' : ''}`}
                                            onClick={() => togglePriority(acc.id)}
                                            disabled={savingPriority}
                                            aria-pressed={settings.priority_account_id === acc.id}
                                            aria-label={settings.priority_account_id === acc.id ? '取消优先使用' : '优先使用'}
                                            title={settings.priority_account_id === acc.id ? '取消优先使用' : '优先消耗此账号的套餐额度，耗尽或失效后恢复默认顺序'}
                                        ><LockKeyhole size={14} /></button>
                                    )}
                                    {kind === 'chatgpt_oauth' && (usage?.plan_type ?? acc.cached_quota?.plan_type ?? '').toLowerCase() !== 'free' && (
                                        <button
                                            className="action-btn"
                                            onClick={() => checkModelIntegrity(acc.id, acc.name)}
                                            disabled={integrityBusy.has(acc.id)}
                                            aria-label="检测模型真伪"
                                            title="检测模型真伪：发一次极短的音频请求，确认 6.3-astra 没有被换成 luna"
                                        ><ScanSearch size={14} className={integrityBusy.has(acc.id) ? 'spinning' : ''} /></button>
                                    )}
                                    <button className="action-btn refresh" onClick={() => handleRefreshOne(acc.id)} disabled={isRefreshing} title={kind === 'antigravity_oauth' ? '刷新模型额度' : '刷新'}><RefreshCw size={14} className={isRefreshing ? 'spinning' : ''} /></button>
                                    {settings.remote_mode === 'client' && effectiveKind(acc) !== 'antigravity_oauth' && (
                                        <button
                                            className="action-btn push"
                                            onClick={() => handlePushToServer(acc.id, acc.name)}
                                            disabled={pushingIds.has(acc.id)}
                                            title="推送到 Server"
                                        >
                                            <UploadCloud size={14} className={pushingIds.has(acc.id) ? 'spinning' : ''} />
                                        </button>
                                    )}
                                    {!isCurrent && !isModelRelay && effectiveKind(acc) !== 'antigravity_oauth' && (
                                        <button className="action-btn switch" onClick={() => onSwitch(acc.id)} disabled={switchingIds.has(acc.id)} title="切换"><ArrowLeftRight size={14} /></button>
                                    )}
                                    {isModelRelay && !relayCurrent.allCurrent && <button className="action-btn switch"
                                        onClick={()=>handleSwitchRelayModel(acc.id,acc.name)} disabled={switchingIds.has(acc.id)}
                                        title={`设为这些模型的当前号：${relayCurrent.models.join('、')}（不影响 Codex / Google）`}><ArrowLeftRight size={14}/></button>}
                                    {kind === 'antigravity_oauth' && !isAntigravityCurrent && (
                                        <button
                                            className="action-btn switch"
                                            onClick={() => handleSwitchAntigravity(acc.id, acc.name)}
                                            disabled={switchingIds.has(acc.id)}
                                            title="切换 Google 当前账号（不影响 Codex 当前账号）"
                                        >
                                            <ArrowLeftRight size={14} />
                                        </button>
                                    )}
                                    {effectiveKind(acc) === 'chatgpt_oauth' && (usage?.plan_type ?? '').toLowerCase() !== 'free' && (
                                        (() => {
                                            const referralProgram = referralProgramForPlan(usage?.plan_type ?? acc.cached_quota?.plan_type);
                                            return referralProgram ? (
                                                <button className="action-btn invite" onClick={() => openInvite(acc.id, acc.name, referralProgram)} title={referralProgram === 'codex_referral_workspace' ? '邀请同事使用 ChatGPT 桌面版' : '邀请朋友使用 ChatGPT 桌面版'}><UserPlus size={14} /></button>
                                            ) : null;
                                        })()
                                    )}
                                    <button className="action-btn delete" onClick={() => setAccountToDelete({ id: acc.id, name: acc.name })} title="删除"><Trash2 size={14} /></button>
                                </div>
                            </div>
                        );
                    })}
                </div>
            </div>

            <div className="account-list-footer">
                <span>共 {filteredAccounts.length} 个账号</span>
                {selectedIds.size > 0 && <span className="selected-info">已选 {selectedIds.size} 个</span>}
                {pushToast && (
                    <span className={`push-toast ${pushToast.type}`} style={{ marginLeft: 'auto' }}>
                        {pushToast.text}
                    </span>
                )}
            </div>

            <ConfirmModal
                isOpen={!!accountToDelete}
                title="确认删除账号"
                message={<p>确定要永久删除账号 <strong translate="no">{accountToDelete?.name}</strong> 吗？<br /><br />此操作不可恢复，删除后有关该账号的本地授权信息将被清除。</p>}
                confirmText="彻底删除"
                onConfirm={() => {
                    if (accountToDelete) {
                        onDelete(accountToDelete.id);
                        setAccountToDelete(null);
                    }
                }}
                onCancel={() => setAccountToDelete(null)}
            />

            {expiryEditor && (
                <div className="modal-overlay" onClick={() => !savingExpiry && setExpiryEditor(null)}>
                    <div className="modal-content account-expiry-modal" onClick={e => e.stopPropagation()}>
                        <div className="account-expiry-modal-header">
                            <div>
                                <h2>账号到期日</h2>
                                <p translate="no">{expiryEditor.name}</p>
                            </div>
                            <button className="close-btn" onClick={() => setExpiryEditor(null)} disabled={savingExpiry}>×</button>
                        </div>
                        <div className="account-expiry-modal-body">
                            <label htmlFor="account-expiry-date">到期日期</label>
                            <input
                                id="account-expiry-date"
                                type="date"
                                value={expiryEditor.value}
                                onChange={e => setExpiryEditor({ ...expiryEditor, value: e.target.value })}
                                disabled={savingExpiry}
                            />
                            <p className="account-expiry-help">ChatGPT / Codex 目前没有提供可靠的订阅到期日接口，因此这里由你手工维护。它不会修改登录 Token、不会当作额度重置时间，也不会触发自动切号。留空保存可清除日期。</p>
                            {expiryError && <p className="account-expiry-error">{expiryError}</p>}
                        </div>
                        <div className="account-expiry-modal-actions">
                            <button
                                className="secondary-btn"
                                onClick={() => setExpiryEditor({ ...expiryEditor, value: '' })}
                                disabled={savingExpiry || !expiryEditor.value}
                            >清除日期</button>
                            <div className="account-expiry-modal-actions-right">
                                <button className="secondary-btn" onClick={() => setExpiryEditor(null)} disabled={savingExpiry}>取消</button>
                                <button className="primary-btn" onClick={saveAccountExpiry} disabled={savingExpiry}>
                                    {savingExpiry ? '保存中…' : '保存'}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            )}

            {primeEditor && (
                <div className="modal-overlay" onClick={() => !savingPrime && setPrimeEditor(null)}>
                    <div className="modal-content account-expiry-modal window-prime-modal" onClick={e => e.stopPropagation()}>
                        <div className="account-expiry-modal-header">
                            <div>
                                <h2>周期保鲜</h2>
                                <p translate="no">{primeEditor.name}</p>
                            </div>
                            <button className="close-btn" onClick={() => setPrimeEditor(null)} disabled={savingPrime}>×</button>
                        </div>
                        <div className="account-expiry-modal-body window-prime-options">
                            {primeEditor.mode === 'five_hour' ? (
                                <label className="window-prime-option">
                                    <input
                                        type="checkbox"
                                        checked={primeEditor.fiveHour}
                                        onChange={e => setPrimeEditor({ ...primeEditor, fiveHour: e.target.checked })}
                                        disabled={savingPrime}
                                    />
                                    <span><strong>接口返回 · 5 小时窗口</strong><small>按 primary_window 实际时长自动识别</small></span>
                                </label>
                            ) : (
                                <label className="window-prime-option">
                                    <input
                                        type="checkbox"
                                        checked={primeEditor.weekly}
                                        onChange={e => setPrimeEditor({ ...primeEditor, weekly: e.target.checked })}
                                        disabled={savingPrime}
                                    />
                                    <span><strong>接口返回 · 7 天窗口</strong><small>按 primary_window 实际时长自动识别</small></span>
                                </label>
                            )}
                            <p className="account-expiry-help">系统默认自动管理全部订阅号，并以 /wham/usage 返回的 primary_window 实际时长判断 5H 或 7D，不绑定套餐名称。首次遇到无法确认是否激活的 100% 窗口时只发一次极小请求；之后按固定 reset_at 到点触发。这里可以单独关闭该账号，client/solo 模式由 Server 单端执行。</p>
                            {(() => {
                                const live = accounts.find(a => a.id === primeEditor.id)?.window_priming;
                                const attempt = live?.last_attempt_at ?? primeEditor.lastAttempt;
                                const success = live?.last_success_at ?? primeEditor.lastSuccess;
                                const error = live ? live.last_error : primeEditor.lastError;
                                const pending = !!live?.bootstrap_request_id && live.bootstrap_request_id !== live.last_bootstrap_request_id;
                                return <div className="window-prime-status">
                                    {attempt && <span>最近尝试：{new Date(attempt).toLocaleString()}</span>}
                                    {success && <span className="ok">最近成功：{new Date(success).toLocaleString()}</span>}
                                    {error && <span className="err">最近结果：{error}</span>}
                                    {pending && <span>请求已入队，等待调度器执行</span>}
                                </div>;
                            })()}
                            {primeError && <p className="account-expiry-error">{primeError}</p>}
                        </div>
                        <div className="account-expiry-modal-actions">
                            <span></span>
                            <div className="account-expiry-modal-actions-right">
                                {(primeEditor.fiveHour || primeEditor.weekly) && (
                                    <button className="secondary-btn" onClick={retryWindowPriming} disabled={savingPrime}
                                        title="明确申请对这个账号再次发送一次极小的模型请求；不会切换当前账号">
                                        手动重试一次
                                    </button>
                                )}
                                <button className="secondary-btn" onClick={() => setPrimeEditor(null)} disabled={savingPrime}>取消</button>
                                <button className="primary-btn" onClick={saveWindowPriming} disabled={savingPrime}>
                                    {savingPrime ? '保存中…' : '保存'}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            )}

            {resetModal && (
                <div className="modal-overlay" onClick={closeResetModal}>
                    <div className="modal-content reset-credit-modal" onClick={e => e.stopPropagation()}>
                        <div className="modal-header">
                            <div className="header-top">
                                <h2>主动重置 · <span translate="no">{resetModal.name}</span></h2>
                                <button className="close-btn" onClick={closeResetModal} disabled={resetting}>×</button>
                            </div>
                        </div>
                        <div className="modal-body">
                            {resetListLoading ? (
                                <p className="modal-tip">正在拉取重置次数明细…</p>
                            ) : resetListError ? (
                                <p className="modal-tip err" role="alert">拉取明细失败：{resetListError}<br />当前可用次数无法确认，不代表已清空。请稍后重试查询。</p>
                            ) : resetList && resetList.length > 0 ? (
                                <>
                                    <p className="modal-tip" style={{ marginBottom: 10 }}>
                                        共 <strong>{resetList.length}</strong> 次，按到期时间排序（最早在前）。所有次数<strong>等价</strong>，区别仅到期时间；<strong>消耗哪条由服务端决定</strong>（通常最早到期优先，客户端无法指定）。
                                    </p>
                                    <ul className="reset-credit-list">
                                        {resetList.map((c, i) => {
                                            const dl = daysLeft(c.expires_at);
                                            const urgency = dl == null ? '' : dl < 3 ? 'urgent' : dl < 7 ? 'warn' : '';
                                            return (
                                                <li key={c.id} className={`reset-credit-row ${urgency}`}>
                                                    <span className="rc-mark">{i === 0 ? '▸' : ''}</span>
                                                    <span className="rc-expiry">{fmtExpiry(c.expires_at)}</span>
                                                    <ResetCreditCountdown expiresAt={c.expires_at} />
                                                    <span className="rc-source">{c.source}</span>
                                                    {i === 0 && <span className="rc-badge">将被消耗</span>}
                                                </li>
                                            );
                                        })}
                                    </ul>
                                    <p className="modal-tip" style={{ marginTop: 8, fontSize: 12, opacity: 0.8 }}>
                                        消耗 1 次会把当前已耗尽的 5H / 周限额窗口立刻清零，此操作不可撤销。若额度还没用到上限，上游会返回「无可重置」且<strong>不扣次数</strong>。
                                    </p>
                                </>
                            ) : (
                                <p className="modal-tip">该账号当前没有可用的主动重置次数。</p>
                            )}
                        </div>
                        <div className="modal-footer">
                            <button type="button" className="btn btn-ghost" onClick={closeResetModal} disabled={resetting}>取消</button>
                            <button type="button" className="btn btn-ghost"
                                onClick={() => openResetModal(resetModal.id, resetModal.name, resetModal.credits)}
                                disabled={resetting || resetListLoading}>重新查询</button>
                            <button
                                type="button"
                                className="btn btn-primary"
                                onClick={handleConsumeReset}
                                disabled={resetting || resetListLoading || !!resetListError || !resetList?.length}
                            >
                                {resetting ? '正在重置…' : '立即重置'}
                            </button>
                        </div>
                    </div>
                </div>
            )}

            {cookieEditor && (
                <div className="modal-overlay" onClick={() => !savingCookie && setCookieEditor(null)}>
                    <div className="modal-content" onClick={e => e.stopPropagation()}>
                        {(() => {
                            const cookieAccount = accounts.find(account => account.id === cookieEditor.id);
                            const isStepFun = cookieAccount?.relay_usage_preset === 'stepfun_plan';
                            return <>
                        <div className="modal-header">
                            <div className="header-top">
                                <h2>{isStepFun ? '修改 StepFun 额度凭证' : '修改 MiMo 配额 Cookie'}</h2>
                                <button className="close-btn" onClick={() => setCookieEditor(null)} disabled={savingCookie}>
                                    ×
                                </button>
                            </div>
                        </div>
                        <div className="modal-body">
                            <p className="modal-tip" style={{ marginBottom: 12 }}>
                                {isStepFun
                                    ? <>账号：<span translate="no">{cookieEditor.name}</span>。登录 <code>platform.stepfun.com</code> 后复制 <code>Oasis-Token</code>，也可粘贴包含它的 Cookie header。</>
                                    : <>账号：<span translate="no">{cookieEditor.name}</span>。登录 <code>platform.xiaomimimo.com</code> 后，从 Network 请求里复制 <code>Cookie:</code> header。</>}
                            </p>
                            <textarea
                                value={cookieEditor.value}
                                onChange={e => setCookieEditor(prev => prev ? { ...prev, value: e.target.value } : prev)}
                                rows={5}
                                placeholder={isStepFun ? 'Oasis-Token=...（或直接粘贴 token）' : 'Cookie: api-platform_serviceToken=...; userId=...; api-platform_ph=...'}
                                style={{ fontFamily: 'ui-monospace, Menlo, monospace', fontSize: 12, width: '100%' }}
                                disabled={savingCookie}
                            />
                        </div>
                        <div className="modal-footer">
                            <button type="button" className="btn btn-ghost" onClick={() => setCookieEditor(null)} disabled={savingCookie}>
                                取消
                            </button>
                            <button type="button" className="btn btn-primary" onClick={handleSaveUsageCookie} disabled={savingCookie}>
                                {savingCookie ? '保存中…' : '保存并刷新'}
                            </button>
                        </div>
                            </>;
                        })()}
                    </div>
                </div>
            )}

            {inviteModal && <ReferralInviteModal key={`${inviteModal.id}:${inviteModal.program}`} {...inviteModal} onClose={() => setInviteModal(null)} />}
        </div>
    );
}
