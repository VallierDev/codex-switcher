import { useState, useEffect, useRef } from 'react';
import { OAuthLink } from './OAuthLink';
import { listen, emit } from '@tauri-apps/api/event';
import { invoke } from '@tauri-apps/api/core';
import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { readFile } from '@tauri-apps/plugin-fs';
import { useAccounts } from '../hooks/useAccounts';
import { RELAY_PRESETS } from '../data/relay_presets';
import { formatPlanLabel } from '../utils/planLabel';
import './AddAccountModal.css';

interface AddAccountModalProps {
    isOpen: boolean;
    onClose: () => void;
    onAdd: (name: string, notes?: string) => Promise<void>;
    onSuccess?: () => void;  // 添加成功后的回调，用于刷新父组件列表
    /** 重新授权已有账号：只显示 OpenAI 授权，预选该账号绑定的出口节点，令牌写回原账号 */
    reauthAccount?: { id: string; name: string; proxy_node?: string | null } | null;
}

type TabType = 'official' | 'openai' | 'google' | 'bulk' | 'relay' | 'session';

interface ImportedSessionInfo {
    email: string | null;
    plan_type: string | null;
    account_id: string | null;
    expires_at: string | null;
    has_refresh_token: boolean;
    id_token_synthetic: boolean;
}
interface ImportedAccountItem {
    account: { id: string; name: string };
    info: ImportedSessionInfo;
}
interface ImportSessionResult {
    ok: ImportedAccountItem[];
    errors: { source_path: string; reason: string }[];
}

interface BulkImportSummary {
    format: string;
    parsed: number;
    errors: string[];
}

interface BulkParsedAccountInfo {
    email: string;
    plan_type: string | null;
    account_id: string | null;
    needs_refresh: boolean;
}

interface BulkImportResult {
    summaries: BulkImportSummary[];
    accounts: BulkParsedAccountInfo[];
    fatal: string[];
}

const BULK_FORMAT_LABEL: Record<string, string> = {
    cpa: 'cpa（codex_credentials）',
    sub2api: 'sub2api',
    cockpit: 'Cockpit',
    'four-segment-rt': '四段RT',
    native: 'codex-switcher',
};

function bytesToBase64(bytes: Uint8Array): string {
    const CHUNK = 0x8000;
    let binary = '';
    for (let i = 0; i < bytes.length; i += CHUNK) {
        const slice = bytes.subarray(i, i + CHUNK);
        binary += String.fromCharCode.apply(null, Array.from(slice));
    }
    return btoa(binary);
}

export function AddAccountModal({ isOpen, onClose, onAdd, onSuccess, reauthAccount }: AddAccountModalProps) {
    const { startOAuthLogin, finalizeOAuthLogin } = useAccounts();
    const [activeTab, setActiveTab] = useState<TabType>('openai');
    const [name, setName] = useState('');
    const [notes, setNotes] = useState('');
    const [loading, setLoading] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [oauthStatus, setOauthStatus] = useState<string>('');
    const [showPasteInput, setShowPasteInput] = useState(false);
    const [callbackInput, setCallbackInput] = useState('');
    const [submittingCallback, setSubmittingCallback] = useState(false);
    const [authLink, setAuthLink] = useState<{ url: string; provider: 'openai' | 'google' } | null>(null);
    const [copyingLink, setCopyingLink] = useState(false);
    const [linkCopyError, setLinkCopyError] = useState<string | null>(null);
    const linkGeneration = useRef(0);
    // OAuth 授权时预选独立出口节点、生图优先级与切号开关
    const [proxyNodes, setProxyNodes] = useState<{ name: string; port: number; group: string }[]>([]);
    const [oauthProxyNode, setOauthProxyNode] = useState<string>('');
    const [oauthImagePriority, setOauthImagePriority] = useState<number>(0);
    const [oauthTextRotation, setOauthTextRotation] = useState<boolean>(false);
    const [oauthImageRotation, setOauthImageRotation] = useState<boolean>(false);
    const oauthProxyNodeRef = useRef<string>('');
    const oauthImagePriorityRef = useRef<number>(0);
    const oauthTextRotationRef = useRef<boolean>(false);
    const oauthImageRotationRef = useRef<boolean>(false);
    useEffect(() => { oauthProxyNodeRef.current = oauthProxyNode; }, [oauthProxyNode]);
    useEffect(() => { oauthImagePriorityRef.current = oauthImagePriority; }, [oauthImagePriority]);
    useEffect(() => { oauthTextRotationRef.current = oauthTextRotation; }, [oauthTextRotation]);
    useEffect(() => { oauthImageRotationRef.current = oauthImageRotation; }, [oauthImageRotation]);
    const reauthAccountIdRef = useRef<string | null>(null);
    reauthAccountIdRef.current = reauthAccount?.id ?? null;
    const isReauth = !!reauthAccount;

    useEffect(() => {
        if (!isOpen) {
            linkGeneration.current++;
            setAuthLink(null);
            setCopyingLink(false);
            setLinkCopyError(null);
            setLoading(false);
            setOauthProxyNode('');
            setOauthImagePriority(0);
            setOauthTextRotation(false);
            setOauthImageRotation(false);
            return () => { linkGeneration.current++; };
        }
        let alive = true;
        if (reauthAccount) {
            setActiveTab('openai');
            setError(null);
            setOauthStatus('');
        }
        invoke<{ name: string; port: number; group: string }[]>('list_proxy_nodes')
            .then(list => {
                if (!alive) return;
                setProxyNodes(list || []);
                // 重新授权：预选账号原来绑定的出口节点（节点表里还有它时）
                const bound = reauthAccount?.proxy_node?.trim();
                if (bound && (list || []).some(n => n.name === bound)) setOauthProxyNode(bound);
            })
            .catch(() => {});
        return () => { alive = false; linkGeneration.current++; };
    }, [isOpen, reauthAccount]);
    // 批量导入
    const [bulkBusy, setBulkBusy] = useState(false);
    const [bulkResult, setBulkResult] = useState<BulkImportResult | null>(null);
    const [bulkError, setBulkError] = useState<string | null>(null);
    // ChatGPT Web session 导入（无 refresh_token，access_token 过期前可用）
    const [sessionInput, setSessionInput] = useState('');
    const [sessionBusy, setSessionBusy] = useState(false);
    const [sessionResult, setSessionResult] = useState<ImportSessionResult | null>(null);
    const [sessionError, setSessionError] = useState<string | null>(null);
    // 中转站（Relay）
    const [relayPresetId, setRelayPresetId] = useState<string>(RELAY_PRESETS[0]?.id ?? 'custom');
    const [relayName, setRelayName] = useState<string>(RELAY_PRESETS[0]?.name ?? '');
    const [relayBaseUrl, setRelayBaseUrl] = useState<string>(RELAY_PRESETS[0]?.base_url ?? '');
    const [relayApiKey, setRelayApiKey] = useState<string>('');
    const [relayUsagePreset, setRelayUsagePreset] = useState<string | null>(
        RELAY_PRESETS[0]?.usage_preset ?? null,
    );
    const [relayUsageCookie, setRelayUsageCookie] = useState<string>('');
    const [relayModelFallback, setRelayModelFallback] = useState<string>(
        RELAY_PRESETS[0]?.model_fallback ?? '',
    );
    // 上游协议：'responses'（默认 / 上游懂 codex /v1/responses）/ 'chat_completions'（GLM 等只懂 /chat/completions 的）
    const [relayProtocol, setRelayProtocol] = useState<string>(
        RELAY_PRESETS[0]?.relay_protocol ?? 'responses',
    );
    // 模型映射用 textarea（"key=value\n..." 格式）展示给用户编辑
    const [relayModelMapText, setRelayModelMapText] = useState<string>(() => {
        const m = RELAY_PRESETS[0]?.model_map;
        return m ? Object.entries(m).map(([k, v]) => `${k}=${v}`).join('\n') : '';
    });
    const [relaySubmitting, setRelaySubmitting] = useState(false);
    const [relayError, setRelayError] = useState<string | null>(null);

    const handlePickRelayPreset = (id: string) => {
        const preset = RELAY_PRESETS.find(p => p.id === id);
        setRelayPresetId(id);
        if (preset) {
            setRelayName(preset.name);
            setRelayBaseUrl(preset.base_url);
            setRelayUsagePreset(preset.usage_preset ?? null);
            setRelayUsageCookie('');
            setRelayModelFallback(preset.model_fallback ?? '');
            setRelayProtocol(preset.relay_protocol ?? 'responses');
            const m = preset.model_map ?? {};
            setRelayModelMapText(Object.entries(m).map(([k, v]) => `${k}=${v}`).join('\n'));
        }
        setRelayError(null);
    };

    /** 把 textarea 文本解析成 { key: value }，忽略空行 / 注释 / 不含 = 的行 */
    const parseModelMapText = (text: string): Record<string, string> => {
        const out: Record<string, string> = {};
        for (const line of text.split('\n')) {
            const trimmed = line.trim();
            if (!trimmed || trimmed.startsWith('#')) continue;
            const eq = trimmed.indexOf('=');
            if (eq <= 0) continue;
            const k = trimmed.slice(0, eq).trim();
            const v = trimmed.slice(eq + 1).trim();
            if (k && v) out[k] = v;
        }
        return out;
    };

    const handleSubmitRelay = async () => {
        setRelayError(null);
        if (!relayName.trim()) {
            setRelayError('账号名不能为空');
            return;
        }
        if (!/^https?:\/\//.test(relayBaseUrl.trim())) {
            setRelayError('Base URL 必须以 http:// 或 https:// 开头');
            return;
        }
        if (relayApiKey.trim().length < 8) {
            setRelayError('API Key 看起来太短');
            return;
        }
        if ((relayUsagePreset === 'mimo_token_plan' || relayUsagePreset === 'stepfun_plan') && !relayUsageCookie.trim()) {
            setRelayError(relayUsagePreset === 'stepfun_plan'
                ? 'StepFun 额度查询需要粘贴 platform.stepfun.com 的 Oasis-Token；如果暂时不查配额，请把余额查询策略改成“不拉取”。'
                : 'MiMo 配额查询需要粘贴 platform.xiaomimimo.com 的 Cookie；如果暂时不查配额，请把余额查询策略改成“不拉取”。');
            return;
        }
        setRelaySubmitting(true);
        try {
            const preset = RELAY_PRESETS.find(p => p.id === relayPresetId);
            const modelMap = parseModelMapText(relayModelMapText);
            const account = await invoke<{ id: string }>('add_relay_account', {
                name: relayName.trim(),
                baseUrl: relayBaseUrl.trim(),
                apiKey: relayApiKey.trim(),
                homepage: preset?.homepage ?? null,
                usagePreset: relayUsagePreset ?? null,
                usageCookie: relayUsageCookie.trim() || null,
                notes: `from preset:${relayPresetId}`,
                modelMap: Object.keys(modelMap).length > 0 ? modelMap : null,
                modelFallback: relayModelFallback.trim() || null,
                relayProtocol: relayProtocol === 'responses' ? null : relayProtocol,
                relayCategory: preset?.category ?? 'aggregator',
            });
            if (preset?.id === 'stepfun_plan') {
                await invoke('refresh_relay_models', { id: account.id });
            }
            await emit('accounts-updated');
            // 重置表单
            setRelayApiKey('');
            setRelayUsageCookie('');
            handleClose();
        } catch (e) {
            setRelayError(typeof e === 'string' ? e : String(e));
        } finally {
            setRelaySubmitting(false);
        }
    };

    // 监听后端发来的授权码
    useEffect(() => {
        if (!isOpen) return;

        const unlisten = listen<string>('oauth-callback-received', async (event) => {
            const code = event.payload;
            setOauthStatus('已获取授权码，正在交换令牌...');
            try {
                const reauthId = reauthAccountIdRef.current;
                const saved = await finalizeOAuthLogin(code, {
                    proxyNode: oauthProxyNodeRef.current || null,
                    imagePriority: oauthImagePriorityRef.current,
                    textAutoSwitchEnabled: oauthTextRotationRef.current,
                    imageAutoSwitchEnabled: oauthImageRotationRef.current,
                    reauthAccountId: reauthId,
                });
                setOauthStatus(!reauthId
                    ? '授权成功！账号已添加。'
                    : saved?.id === reauthId
                        ? '重新授权成功！已更新原账号的登录状态。'
                        : '授权成功，但登录的是同邮箱下另一个工作区，已写入对应的账号。');
                setLoading(false);
                // 延迟关闭模态框，让用户看到成功提示
                setTimeout(() => {
                    onSuccess?.();  // 通知父组件刷新列表
                    onClose();
                }, 1000);
            } catch (err) {
                setError(String(err));
                setOauthStatus('');
                setLoading(false);
            }
        });

        return () => {
            unlisten.then(f => f());
        };
    }, [isOpen, finalizeOAuthLogin]);

    useEffect(() => {
        if (!isOpen) return;

        const unlisten = listen<string>('oauth-login-failed', (event) => {
            linkGeneration.current++;
            setAuthLink(null);
            setCopyingLink(false);
            setLinkCopyError(null);
            setOauthStatus('');
            setError(event.payload);
            setLoading(false);
        });

        return () => {
            unlisten.then(f => f());
        };
    }, [isOpen]);

    useEffect(() => {
        if (!isOpen) return;
        const unlisten = listen<string>('antigravity-oauth-callback-received', async (event) => {
            setOauthStatus('已获取 Google 授权码，正在验证账号和项目...');
            try {
                await invoke('finalize_antigravity_oauth_login', { code: event.payload });
                setOauthStatus('Google Antigravity 账号已添加。');
                setLoading(false);
                setTimeout(() => {
                    onSuccess?.();
                    onClose();
                }, 1000);
            } catch (err) {
                setError(String(err));
                setOauthStatus('');
                setLoading(false);
            }
        });
        return () => { unlisten.then(f => f()); };
    }, [isOpen, onClose, onSuccess]);

    if (!isOpen) return null;

    // 处理官方导入
    const handleSubmitOfficial = async (e: React.FormEvent) => {
        e.preventDefault();
        if (!name.trim()) {
            setError('请输入账号名称');
            return;
        }

        setLoading(true);
        setError(null);

        try {
            await onAdd(name.trim(), notes.trim() || undefined);
            handleClose();
        } catch (err) {
            setError(String(err));
        } finally {
            setLoading(false);
        }
    };

    // 处理 OpenAI 登录
    const handleOpenAILogin = async () => {
        setLoading(true);
        setError(null);
        setOauthStatus('正在启动官方浏览器授权...');

        try {
            // 启动 OAuth 后端任务，后端会处理打开浏览器和启动监听
            await startOAuthLogin();
            setOauthStatus('请在打开的浏览器窗口中完成 OpenAI 授权...');
        } catch (err) {
            setError(String(err));
            setOauthStatus('');
            setLoading(false);
        }
    };

    // 使用选定的独立出口节点启动全新零 Cookie Chrome 进行 OpenAI 授权，避免浏览器 IP / Cookie 关联
    const handleProxiedChromeLogin = async () => {
        if (!oauthProxyNode) {
            setError('请先在上方选择一个出口节点');
            return;
        }
        setLoading(true);
        setError(null);
        setAuthLink(null);
        setLinkCopyError(null);
        setOauthStatus(`正在通过节点 ${oauthProxyNode} 启动独立 Chrome 授权...`);
        try {
            const url = await startOAuthLogin(false);
            await invoke('open_oauth_url_in_proxied_chrome', {
                url,
                proxyNode: oauthProxyNode,
            });
            setOauthStatus(`已在独立隔离 Chrome 中打开授权（出口节点：${oauthProxyNode}），登录完成后会自动回传...`);
        } catch (err) {
            setError(String(err));
            setOauthStatus('');
            setLoading(false);
        }
    };

    const copyPreparedLink = async (url: string, generation: number) => {
        setCopyingLink(true);
        setLinkCopyError(null);
        try {
            await invoke('copy_to_clipboard', { text: url });
            if (generation === linkGeneration.current) {
                setOauthStatus('授权链接已复制，请粘贴到目标浏览器完成授权，回调会自动回到本应用...');
            }
        } catch (err) {
            if (generation === linkGeneration.current) {
                setLinkCopyError(String(err));
                setOauthStatus('自动复制失败。请在下方选择完整链接手动复制，或重试复制。');
            }
        } finally {
            if (generation === linkGeneration.current) setCopyingLink(false);
        }
    };

    const prepareOAuthLink = async (provider: 'openai' | 'google') => {
        const generation = ++linkGeneration.current;
        setLoading(true);
        setError(null);
        setAuthLink(null);
        setLinkCopyError(null);
        setOauthStatus('正在生成授权链接...');
        try {
            const url = provider === 'openai'
                ? await startOAuthLogin(false)
                : await invoke<string>('start_antigravity_oauth_login', { openBrowser: false });
            if (generation !== linkGeneration.current) return;
            setAuthLink({ url, provider });
            await copyPreparedLink(url, generation);
        } catch (err) {
            if (generation === linkGeneration.current) {
                setError(String(err));
                setOauthStatus('');
                setLoading(false);
            }
        }
    };
    const handleCopyOAuthLink = () => prepareOAuthLink('openai');

    const handleAntigravityLogin = async () => {
        setLoading(true);
        setError(null);
        setOauthStatus('正在启动 Google Antigravity 授权...');
        try {
            await invoke<string>('start_antigravity_oauth_login', { openBrowser: true });
            setOauthStatus('请在浏览器中完成 Google 授权...');
        } catch (err) {
            setError(String(err));
            setOauthStatus('');
            setLoading(false);
        }
    };

    const handleCopyAntigravityOAuthLink = () => prepareOAuthLink('google');

    const handleClose = () => {
        linkGeneration.current++;
        void invoke('cancel_oauth_login').catch(err => {
            console.warn('Failed to cancel pending OAuth login:', err);
        });
        setAuthLink(null);
        setLinkCopyError(null);
        setCopyingLink(false);
        // OAuth 进行中也允许关闭，并立即释放后端回调监听端口。
        setName('');
        setNotes('');
        setError(null);
        setOauthStatus('');
        setLoading(false);
        setShowPasteInput(false);
        setCallbackInput('');
        // 批量导入结果保留到下次打开（用户可能想再回来看），但 bulkBusy 防误触
        // Session 导入：成功后清空输入避免重复提交；保留 result 供回头看
        if (sessionResult && sessionResult.ok.length > 0) {
            setSessionInput('');
        }
        onClose();
    };

    const handleBulkPickAndImport = async () => {
        setBulkError(null);
        setBulkResult(null);
        const selection = await openDialog({
            multiple: true,
            filters: [
                { name: '账号导入文件', extensions: ['json', 'zip', 'txt'] },
                { name: '所有文件', extensions: ['*'] },
            ],
        });
        const paths: string[] = Array.isArray(selection) ? selection : (selection ? [selection] : []);
        if (paths.length === 0) return;
        setBulkBusy(true);
        try {
            const files = await Promise.all(paths.map(async (p) => {
                const bytes = await readFile(p);
                const filename = p.split(/[\\/]/).pop() || p;
                return { filename, content_b64: bytesToBase64(bytes) };
            }));
            const r = await invoke<BulkImportResult>('bulk_import_accounts', { files });
            setBulkResult(r);
            onSuccess?.();
        } catch (e: any) {
            setBulkError(`${e}`);
        } finally {
            setBulkBusy(false);
        }
    };

    // ChatGPT Web session 导入：粘贴 chatgpt.com 的 session JSON（带 accessToken）
    // → 转成我们的 auth.json 并落库。源逻辑参考 gtxx3600/GPTSession2CPAandSub2API。
    // 没有 refresh_token，约 30 天后 access_token 过期需要重新导入。
    const handleSessionImport = async () => {
        setSessionError(null);
        setSessionResult(null);
        if (!sessionInput.trim()) {
            setSessionError('请粘贴 ChatGPT session JSON');
            return;
        }
        setSessionBusy(true);
        try {
            const r = await invoke<ImportSessionResult>('import_chatgpt_session', {
                sessionJson: sessionInput,
            });
            setSessionResult(r);
            if (r.ok.length > 0) {
                await emit('accounts-updated');
                onSuccess?.();
            }
        } catch (e: any) {
            setSessionError(String(e));
        } finally {
            setSessionBusy(false);
        }
    };

    // 浏览器跳不回本机时手动提交回调链接
    const handleSubmitCallback = async () => {
        const input = callbackInput.trim();
        if (!input) return;
        setSubmittingCallback(true);
        setError(null);
        try {
            await invoke('submit_oauth_callback', { input });
            // 后端会派发 oauth-callback-received，useEffect 里的监听会走 finalize 流程
            setOauthStatus('已提交回调链接，正在交换令牌...');
            setCallbackInput('');
            setShowPasteInput(false);
        } catch (err) {
            setError(String(err));
        } finally {
            setSubmittingCallback(false);
        }
    };

    return (
        <div className="modal-overlay" onClick={handleClose}>
            <div
                className={`modal-content${activeTab === 'relay' ? ' modal-wide' : ''}`}
                onClick={e => e.stopPropagation()}
            >
                <div className="modal-header">
                    <div className="header-top">
                        <h2>{isReauth ? `重新授权 ${reauthAccount!.name}` : '添加账号'}</h2>
                        <button className="close-btn" onClick={handleClose}>
                            ×
                        </button>
                    </div>
                    {!isReauth && <div className="modal-tabs">
                        <button
                            className={`tab-item ${activeTab === 'openai' ? 'active' : ''}`}
                            onClick={() => !loading && setActiveTab('openai')}
                        >
                            OpenAI 登录 (推荐)
                        </button>
                        <button
                            className={`tab-item ${activeTab === 'official' ? 'active' : ''}`}
                            onClick={() => !loading && setActiveTab('official')}
                        >
                            从官方导入
                        </button>
                        <button
                            className={`tab-item ${activeTab === 'google' ? 'active' : ''}`}
                            onClick={() => !loading && setActiveTab('google')}
                        >
                            Google / Antigravity
                        </button>
                        <button
                            className={`tab-item ${activeTab === 'bulk' ? 'active' : ''}`}
                            onClick={() => !loading && setActiveTab('bulk')}
                        >
                            批量导入文件
                        </button>
                        <button
                            className={`tab-item ${activeTab === 'session' ? 'active' : ''}`}
                            onClick={() => !loading && setActiveTab('session')}
                        >
                            Session 导入
                        </button>
                        {/* "中转站" tab moved to dedicated AddRelayModal — see App.tsx 顶部 "+ 添加中转" 按钮 */}
                    </div>}
                </div>

                <div className="modal-body">
                    {activeTab === 'bulk' ? (
                        <div className="bulk-panel">
                            <p className="modal-tip">
                                自动识别格式，可一次选多个文件：<b>cpa</b>（codex_credentials zip / 单 .json）、
                                <b> sub2api</b>、<b>Cockpit</b>、<b>四段RT</b>
                                （<code>email----xxx----xxx----rt_xxx</code>）、
                                <b> codex-switcher 原生 accounts.json</b>。
                                同邮箱已存在的账号会跳过，不覆盖现有 token。
                            </p>
                            <button
                                className="btn btn-primary btn-full"
                                style={{ padding: '14px' }}
                                onClick={handleBulkPickAndImport}
                                disabled={bulkBusy}
                            >
                                {bulkBusy ? '导入中…' : '选择文件并导入'}
                            </button>
                            {bulkError && <div className="error-msg" style={{ marginTop: 12 }}>{bulkError}</div>}
                            {bulkResult && (
                                <div className="bulk-result" style={{ marginTop: 16 }}>
                                    <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap', marginBottom: 12 }}>
                                        <span className="bulk-stat">解析 {bulkResult.summaries.reduce((s, x) => s + x.parsed, 0)}</span>
                                        <span className="bulk-stat ok">新增 {bulkResult.accounts.length}</span>
                                        {bulkResult.summaries.reduce((s, x) => s + x.parsed, 0) - bulkResult.accounts.length > 0 && (
                                            <span className="bulk-stat skip">
                                                跳过 {bulkResult.summaries.reduce((s, x) => s + x.parsed, 0) - bulkResult.accounts.length}（同名）
                                            </span>
                                        )}
                                        {bulkResult.fatal.length > 0 && (
                                            <span className="bulk-stat fail">失败 {bulkResult.fatal.length}</span>
                                        )}
                                    </div>
                                    {bulkResult.summaries.map((s, i) => (
                                        <div key={i} className="bulk-summary-item">
                                            <span className="format-tag">{BULK_FORMAT_LABEL[s.format] || s.format}</span>
                                            <span>解析 {s.parsed} 个账号</span>
                                        </div>
                                    ))}
                                    {bulkResult.fatal.map((msg, i) => (
                                        <div key={`f-${i}`} className="bulk-fatal">⚠️ {msg}</div>
                                    ))}
                                    {bulkResult.accounts.length > 0 && (
                                        <details style={{ marginTop: 8 }}>
                                            <summary style={{ cursor: 'pointer', color: '#aaa', fontSize: '12.5px', padding: '6px 0' }}>
                                                新增账号详情（{bulkResult.accounts.length}）
                                            </summary>
                                            <table className="bulk-table">
                                                <thead>
                                                    <tr><th>Email</th><th>Plan</th><th>状态</th></tr>
                                                </thead>
                                                <tbody>
                                                    {bulkResult.accounts.map((a, i) => (
                                                        <tr key={i}>
                                                            <td>{a.email}</td>
                                                            <td>{formatPlanLabel(a.plan_type) || '—'}</td>
                                                            <td>{a.needs_refresh ? <span className="needs-refresh">⚠ 仅 RT，首次请求自动 refresh</span> : '✓ ready'}</td>
                                                        </tr>
                                                    ))}
                                                </tbody>
                                            </table>
                                        </details>
                                    )}
                                </div>
                            )}
                        </div>
                    ) : activeTab === 'session' ? (
                        <div className="bulk-panel">
                            <p className="modal-tip">
                                粘贴 <b>chatgpt.com 网页登录的 session JSON</b>（带 <code>accessToken / user.email / account.id</code>），
                                绕过 Codex 手机验证。支持单个对象、对象数组、或者嵌套容器，会自动递归识别。
                                <br />
                                <b style={{ color: 'var(--text-secondary)' }}>注意：</b>
                                Web session 没有 <code>refresh_token</code>，<code>access_token</code> 失效（约 30 天）后账号会变成不可用，
                                需要重新粘贴一次新 session。Plus 账号能正常调用模型，Free 账号即使导入也无 API 权限。
                            </p>
                            <textarea
                                className="text-input"
                                style={{ width: '100%', minHeight: 260, fontFamily: 'monospace', fontSize: 12 }}
                                value={sessionInput}
                                onChange={e => setSessionInput(e.target.value)}
                                placeholder={`{\n  "user": {"id": "user-...", "email": "you@example.com"},\n  "expires": "2026-08-06T14:29:36.155Z",\n  "account": {"id": "uuid", "planType": "plus"},\n  "accessToken": "eyJhbGciOi...",\n  "sessionToken": "..."\n}`}
                                disabled={sessionBusy}
                            />
                            <div style={{ display: 'flex', gap: 8, marginTop: 12 }}>
                                <button
                                    className="btn btn-primary"
                                    style={{ flex: 1, padding: '12px' }}
                                    onClick={handleSessionImport}
                                    disabled={sessionBusy || !sessionInput.trim()}
                                >
                                    {sessionBusy ? '导入中…' : '解析并导入'}
                                </button>
                                <button
                                    className="btn btn-ghost"
                                    onClick={() => { setSessionInput(''); setSessionResult(null); setSessionError(null); }}
                                    disabled={sessionBusy || (!sessionInput && !sessionResult && !sessionError)}
                                >
                                    清空
                                </button>
                            </div>
                            {sessionError && <div className="error-message" style={{ marginTop: 12 }}>{sessionError}</div>}
                            {sessionResult && (
                                <div className="bulk-result" style={{ marginTop: 16 }}>
                                    <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap', marginBottom: 12 }}>
                                        <span className="bulk-stat ok">新增 {sessionResult.ok.length}</span>
                                        {sessionResult.errors.length > 0 && (
                                            <span className="bulk-stat fail">失败 {sessionResult.errors.length}</span>
                                        )}
                                    </div>
                                    {sessionResult.ok.length > 0 && (
                                        <details open style={{ marginTop: 8 }}>
                                            <summary style={{ cursor: 'pointer', color: 'var(--text-secondary)', fontSize: 12.5, padding: '6px 0' }}>
                                                导入账号详情（{sessionResult.ok.length}）
                                            </summary>
                                            <table className="bulk-table">
                                                <thead>
                                                    <tr><th>Email</th><th>Plan</th><th>说明</th></tr>
                                                </thead>
                                                <tbody>
                                                    {sessionResult.ok.map((item, i) => (
                                                        <tr key={i}>
                                                            <td translate="no">{item.info.email || item.account.name}</td>
                                                            <td>{formatPlanLabel(item.info.plan_type) || '—'}</td>
                                                            <td>
                                                                {item.info.has_refresh_token
                                                                    ? '✓ 含 refresh_token'
                                                                    : <span className="needs-refresh">⚠ 无 refresh_token，到期后需重新导入</span>}
                                                                {item.info.id_token_synthetic ? '（id_token 合成）' : ''}
                                                            </td>
                                                        </tr>
                                                    ))}
                                                </tbody>
                                            </table>
                                        </details>
                                    )}
                                    {sessionResult.errors.length > 0 && (
                                        <details open style={{ marginTop: 8 }}>
                                            <summary style={{ cursor: 'pointer', color: 'var(--danger, #c54)', fontSize: 12.5, padding: '6px 0' }}>
                                                失败项（{sessionResult.errors.length}）
                                            </summary>
                                            {sessionResult.errors.map((err, i) => (
                                                <div key={i} className="bulk-fatal">⚠ {err.source_path}: {err.reason}</div>
                                            ))}
                                        </details>
                                    )}
                                </div>
                            )}
                        </div>
                    ) : activeTab === 'relay' ? (
                        <div className="relay-panel">
                            <p className="modal-tip" style={{ marginBottom: 12 }}>
                                选预设自动填 base_url，贴 API Key 即可。也支持 <code>codexswitch://</code> deep link。
                            </p>

                            <div className="relay-form-grid">
                            <div className="form-group form-group-full">
                                <label htmlFor="relay-preset">预设</label>
                                <select
                                    id="relay-preset"
                                    value={relayPresetId}
                                    onChange={e => handlePickRelayPreset(e.target.value)}
                                    disabled={relaySubmitting}
                                >
                                    {RELAY_PRESETS.map(p => (
                                        <option key={p.id} value={p.id}>
                                            {p.name}{p.description ? ` — ${p.description}` : ''}
                                        </option>
                                    ))}
                                </select>
                            </div>

                            <div className="form-group">
                                <label htmlFor="relay-name">账号名称 *</label>
                                <input
                                    id="relay-name"
                                    type="text"
                                    value={relayName}
                                    onChange={e => setRelayName(e.target.value)}
                                    disabled={relaySubmitting}
                                    placeholder="例如：unity2-工作"
                                />
                            </div>

                            <div className="form-group">
                                <label htmlFor="relay-base">Base URL *</label>
                                <input
                                    id="relay-base"
                                    type="text"
                                    value={relayBaseUrl}
                                    onChange={e => setRelayBaseUrl(e.target.value)}
                                    disabled={relaySubmitting}
                                    placeholder="https://unity2.ai"
                                    style={{ fontFamily: 'ui-monospace, Menlo, monospace' }}
                                />
                            </div>

                            <div className="form-group">
                                <label htmlFor="relay-key">API Key (sk-... / tp-...) *</label>
                                <input
                                    id="relay-key"
                                    type="password"
                                    value={relayApiKey}
                                    onChange={e => setRelayApiKey(e.target.value)}
                                    disabled={relaySubmitting}
                                    placeholder="sk-... / tp-..."
                                    style={{ fontFamily: 'ui-monospace, Menlo, monospace' }}
                                />
                            </div>

                            <div className="form-group">
                                <label htmlFor="relay-usage">余额查询策略</label>
                                <select
                                    id="relay-usage"
                                    value={relayUsagePreset ?? 'auto'}
                                    onChange={e => setRelayUsagePreset(e.target.value || null)}
                                    disabled={relaySubmitting}
                                >
                                    <option value="auto">自动探测（推荐 · new-api / sub2api 都能识别）</option>
                                    <option value="none">不拉取</option>
                                    <option value="openai_compat">openai_compat (GET /v1/usage)</option>
                                    <option value="glm_zhipu">glm_zhipu (GLM 自家 quota 接口)</option>
                                    <option value="kimi_coding">kimi_coding (Kimi 编程套餐 5H / 7D)</option>
                                    <option value="mimo_token_plan">mimo_token_plan (MiMo 控制台 Cookie)</option>
                                    <option value="stepfun_plan">stepfun_plan (StepFun 控制台 Oasis-Token)</option>
                                </select>
                            </div>

                            {(relayUsagePreset === 'mimo_token_plan' || relayUsagePreset === 'stepfun_plan') && (
                                <div className="form-group form-group-full">
                                    <label htmlFor="relay-usage-cookie">
                                        {relayUsagePreset === 'stepfun_plan' ? 'StepFun 额度凭证' : 'MiMo 配额 Cookie'} <span style={{ color: 'var(--text-muted)', fontWeight: 'normal', fontSize: 12 }}>
                                            {relayUsagePreset === 'stepfun_plan'
                                                ? '登录 platform.stepfun.com 后复制 Oasis-Token，也可粘贴 Cookie header'
                                                : '登录 platform.xiaomimimo.com 后，从 Network 复制 Cookie header'}
                                        </span>
                                    </label>
                                    <textarea
                                        id="relay-usage-cookie"
                                        value={relayUsageCookie}
                                        onChange={e => setRelayUsageCookie(e.target.value)}
                                        disabled={relaySubmitting}
                                        rows={3}
                                        placeholder={relayUsagePreset === 'stepfun_plan'
                                            ? 'Oasis-Token=...（或直接粘贴 token）'
                                            : 'Cookie: api-platform_serviceToken=...; userId=...; api-platform_ph=...'}
                                        style={{ fontFamily: 'ui-monospace, Menlo, monospace', fontSize: 12, width: '100%' }}
                                    />
                                    <p className="modal-tip" style={{ margin: '6px 0 0', fontSize: 12 }}>
                                        {relayUsagePreset === 'stepfun_plan'
                                            ? '该凭证只用于查询 Step Plan 额度，不会参与模型请求；实际调用仍使用上面的 Step API Key。'
                                            : '这里的 Cookie 只用于查询 Token Plan 用量，不会参与模型请求。实际调用仍使用上面的 tp-key。'}
                                    </p>
                                </div>
                            )}

                            <div className="form-group">
                                <label htmlFor="relay-protocol">
                                    上游协议 <span style={{ color: 'var(--text-muted)', fontWeight: 'normal', fontSize: 12 }}>
                                        中转站讲什么 wire format
                                    </span>
                                </label>
                                <select
                                    id="relay-protocol"
                                    value={relayProtocol}
                                    onChange={e => setRelayProtocol(e.target.value)}
                                    disabled={relaySubmitting}
                                >
                                    <option value="responses">responses（默认 / Unity2、ChatGPT、OpenAI key）</option>
                                    <option value="chat_completions">chat_completions（GLM/MiMo Coding Plan / 通用 OpenAI Chat）</option>
                                </select>
                            </div>

                            <div className="form-group">
                                <label htmlFor="relay-model-fallback">
                                    模型兜底 <span style={{ color: 'var(--text-muted)', fontWeight: 'normal', fontSize: 12 }}>
                                        客户端发的 model 没命中映射时，统一替换成这个
                                    </span>
                                </label>
                                <input
                                    id="relay-model-fallback"
                                    type="text"
                                    value={relayModelFallback}
                                    onChange={e => setRelayModelFallback(e.target.value)}
                                    disabled={relaySubmitting}
                                    placeholder="如 glm-5.1（留空 = 透传不替换）"
                                    style={{ fontFamily: 'ui-monospace, Menlo, monospace' }}
                                />
                            </div>

                            <div className="form-group form-group-full">
                                <label htmlFor="relay-model-map">
                                    模型映射表 <span style={{ color: 'var(--text-muted)', fontWeight: 'normal', fontSize: 12 }}>
                                        每行 <code>客户端model=中转站model</code>
                                    </span>
                                </label>
                                <textarea
                                    id="relay-model-map"
                                    value={relayModelMapText}
                                    onChange={e => setRelayModelMapText(e.target.value)}
                                    disabled={relaySubmitting}
                                    rows={3}
                                    placeholder={'gpt-5.5=glm-5.1\ngpt-4o=glm-5\ngpt-4o-mini=glm-5.1-x'}
                                    style={{ fontFamily: 'ui-monospace, Menlo, monospace', fontSize: 12, width: '100%' }}
                                />
                            </div>
                            </div>{/* end relay-form-grid */}

                            {relayError && <div className="error-message">{relayError}</div>}

                            <div className="modal-footer" style={{ padding: '16px 0 0', border: 'none' }}>
                                <button type="button" className="btn btn-ghost" onClick={handleClose} disabled={relaySubmitting}>
                                    取消
                                </button>
                                <button type="button" className="btn btn-primary" onClick={handleSubmitRelay} disabled={relaySubmitting}>
                                    {relaySubmitting ? '导入中…' : '导入中转站'}
                                </button>
                            </div>
                        </div>
                    ) : activeTab === 'google' ? (
                        <div className="oauth-content">
                            <div className="oauth-icon">◆</div>
                            <h3 style={{ marginBottom: '8px', color: 'var(--text-primary)' }}>Google Antigravity OAuth</h3>
                            <p className="oauth-desc">
                                授权后 Gemini 模型通过 Codex Switcher 原生路由；不会修改 Codex 的 OpenAI 登录身份。
                            </p>
                            <button
                                className="btn btn-primary btn-full"
                                style={{ padding: '14px' }}
                                onClick={handleAntigravityLogin}
                                disabled={loading}
                            >
                                {authLink ? '等待浏览器授权…' : loading ? '处理中...' : '连接 Google 账号'}
                            </button>
                            <button
                                className="btn btn-ghost btn-full"
                                style={{ marginTop: '8px' }}
                                onClick={handleCopyAntigravityOAuthLink}
                                disabled={loading}
                                type="button"
                                title="不打开默认浏览器，把 Google 授权链接复制到剪贴板"
                            >
                                复制授权链接（指定浏览器登录）
                            </button>
                            {!loading && (
                                <button className="btn btn-ghost btn-full" style={{ marginTop: '12px' }} onClick={handleClose}>取消</button>
                            )}
                            {oauthStatus && <div className="oauth-status">{oauthStatus}</div>}
                            {authLink?.provider === 'google' && <OAuthLink url={authLink.url} error={linkCopyError}
                                copying={copyingLink} onCopy={() => void copyPreparedLink(authLink.url, linkGeneration.current)} />}
                            {error && <div className="error-message" style={{ marginTop: '16px' }}>{error}</div>}
                        </div>
                    ) : activeTab === 'official' ? (
                        <form onSubmit={handleSubmitOfficial}>
                            <p className="modal-tip">
                                将从本地官方 Codex 的登录状态 (`auth.json`) 中提取认证信息。
                            </p>

                            <div className="form-group">
                                <label htmlFor="name">账号名称 *</label>
                                <input
                                    id="name"
                                    type="text"
                                    value={name}
                                    onChange={e => setName(e.target.value)}
                                    placeholder="例如：工作账号、个人账号"
                                    disabled={loading}
                                    autoFocus
                                />
                            </div>

                            <div className="form-group">
                                <label htmlFor="notes">备注</label>
                                <textarea
                                    id="notes"
                                    value={notes}
                                    onChange={e => setNotes(e.target.value)}
                                    placeholder="可选的备注信息..."
                                    disabled={loading}
                                    rows={3}
                                />
                            </div>

                            {error && <div className="error-message">{error}</div>}

                            <div className="modal-footer" style={{ padding: '16px 0 0', border: 'none' }}>
                                <button type="button" className="btn btn-ghost" onClick={handleClose} disabled={loading}>
                                    取消
                                </button>
                                <button type="submit" className="btn btn-primary" disabled={loading}>
                                    {loading ? '导入中...' : '导入当前账号'}
                                </button>
                            </div>
                        </form>
                    ) : (
                        <div className="oauth-content">
                            <div className="oauth-icon">🛡️</div>
                            <h3 style={{ marginBottom: '8px', color: 'var(--text-primary)' }}>官方 OAuth 授权</h3>
                            <p className="oauth-desc">
                                {isReauth
                                    ? `该账号登录已失效。用下面的节点打开独立 Chrome，登录 ${reauthAccount!.name} 后令牌会写回原账号，节点、备注、生图与切号设置保持不变。`
                                    : '直接通过 OpenAI 官方渠道登录。支持令牌自动续期，多账号切换更稳定，无需再手动更新 `auth.json`。'}
                            </p>

                            <div
                                style={{
                                    display: 'grid',
                                    gridTemplateColumns: '1fr 1fr',
                                    gap: 10,
                                    width: '100%',
                                    marginBottom: 14,
                                    padding: '10px 12px',
                                    borderRadius: 8,
                                    background: 'rgba(255, 255, 255, 0.03)',
                                    border: '1px solid var(--border-color, rgba(255,255,255,0.1))',
                                    textAlign: 'left',
                                }}
                            >
                                <div className="form-group" style={{ marginBottom: 0, gridColumn: isReauth ? '1 / -1' : undefined }}>
                                    <label htmlFor="oauth-proxy-node" style={{ fontSize: 12, marginBottom: 4 }}>
                                        出口节点（换码即走此节点）
                                    </label>
                                    <select
                                        id="oauth-proxy-node"
                                        value={oauthProxyNode}
                                        onChange={e => setOauthProxyNode(e.target.value)}
                                        style={{ width: '100%', fontSize: 12 }}
                                    >
                                        {proxyNodes.length > 0
                                            ? <option value="" disabled>请选择出口节点（必选）</option>
                                            : <option value="">默认（Clash Verge · ChatGPT）</option>}
                                        {proxyNodes.some(n => n.group === 'annual250') && (
                                            <optgroup label="250 年费节点">
                                                {proxyNodes
                                                    .filter(n => n.group === 'annual250')
                                                    .map(n => (
                                                        <option key={n.name} value={n.name}>
                                                            {n.name} · :{n.port}
                                                        </option>
                                                    ))}
                                            </optgroup>
                                        )}
                                        {proxyNodes.some(n => n.group !== 'annual250') && (
                                            <optgroup label="CPM / 节点表">
                                                {proxyNodes
                                                    .filter(n => n.group !== 'annual250')
                                                    .map(n => (
                                                        <option key={n.name} value={n.name}>
                                                            {n.name} · :{n.port}
                                                        </option>
                                                    ))}
                                            </optgroup>
                                        )}
                                    </select>
                                    {isReauth && proxyNodes.length > 0 && (() => {
                                        const bound = reauthAccount!.proxy_node?.trim();
                                        if (!bound) return <div style={{ fontSize: 11.5, marginTop: 4, color: 'var(--text-tertiary)' }}>该账号原来没有绑定节点，选好的节点会绑定给它。</div>;
                                        if (!proxyNodes.some(n => n.name === bound)) return <div style={{ fontSize: 11.5, marginTop: 4, color: 'var(--warning, #f59e0b)' }}>原节点 {bound} 不在本机节点表，请另选一个。</div>;
                                        return oauthProxyNode && oauthProxyNode !== bound
                                            ? <div style={{ fontSize: 11.5, marginTop: 4, color: 'var(--warning, #f59e0b)' }}>已改成 {oauthProxyNode}，授权后账号会改绑到这个节点（原 {bound}）。</div>
                                            : <div style={{ fontSize: 11.5, marginTop: 4, color: 'var(--text-tertiary)' }}>已选好该账号原来的节点。</div>;
                                    })()}
                                </div>
                                {!isReauth && <>
                                <div className="form-group" style={{ marginBottom: 0 }}>
                                    <label htmlFor="oauth-image-priority" style={{ fontSize: 12, marginBottom: 4 }}>
                                        生图优先级
                                    </label>
                                    <select
                                        id="oauth-image-priority"
                                        value={oauthImagePriority}
                                        onChange={e => {
                                            const next = Number(e.target.value);
                                            setOauthImagePriority(next);
                                            if (next > 0) setOauthImageRotation(true);
                                        }}
                                        style={{ width: '100%', fontSize: 12 }}
                                    >
                                        <option value={0}>普通（默认，全池均衡）</option>
                                        <option value={10}>🔥 优先燃尽（高风险/一次性号先跑）</option>
                                        <option value={20}>⚡ 最高优先（最先燃尽）</option>
                                        <option value={-10}>🌙 备用（其他号忙或受限时再用）</option>
                                    </select>
                                </div>
                                <div
                                    style={{
                                        gridColumn: '1 / -1',
                                        display: 'flex',
                                        gap: 18,
                                        alignItems: 'center',
                                        paddingTop: 2,
                                        fontSize: 12.5,
                                        color: 'var(--text-secondary)',
                                    }}
                                >
                                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                                        <input
                                            type="checkbox"
                                            checked={oauthTextRotation}
                                            onChange={e => setOauthTextRotation(e.target.checked)}
                                        />
                                        常规切号
                                    </label>
                                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                                        <input
                                            type="checkbox"
                                            checked={oauthImageRotation}
                                            onChange={e => setOauthImageRotation(e.target.checked)}
                                        />
                                        生图切号
                                    </label>
                                </div>
                                </>}
                            </div>

                            <button
                                className="btn btn-primary btn-full"
                                style={{ padding: '14px' }}
                                onClick={handleProxiedChromeLogin}
                                disabled={loading || !oauthProxyNode}
                                type="button"
                                title={oauthProxyNode
                                    ? `启动全新零 Cookie 隔离 Chrome（走节点 ${oauthProxyNode}）完成授权，避免与已有账号 IP/Cookie 关联`
                                    : '请先在上方选择一个出口节点，即可用该节点打开独立隔离 Chrome 授权'}
                            >
                                {oauthProxyNode
                                    ? `🌐 用 ${oauthProxyNode} 打开独立 Chrome 授权`
                                    : '🌐 用指定节点打开独立 Chrome 授权（先选节点）'}
                            </button>

                            {/* 默认浏览器只能从默认 IP 出口；有节点可选时不提供 */}
                            {proxyNodes.length === 0 && (
                                <button
                                    className="btn btn-ghost btn-full"
                                    style={{ marginTop: '8px' }}
                                    onClick={handleOpenAILogin}
                                    disabled={loading}
                                >
                                    {authLink ? '等待浏览器授权…' : loading && oauthStatus ? '处理中...' : '使用默认浏览器登录 OpenAI'}
                                </button>
                            )}

                            <button
                                className="btn btn-ghost btn-full"
                                style={{ marginTop: '8px' }}
                                onClick={handleCopyOAuthLink}
                                disabled={loading || (proxyNodes.length > 0 && !oauthProxyNode)}
                                type="button"
                                title="不打开默认浏览器，把授权链接复制到剪贴板，由你粘贴到目标浏览器"
                            >
                                复制授权链接（指定浏览器登录）
                            </button>

                            {!loading && (
                                <button
                                    className="btn btn-ghost btn-full"
                                    style={{ marginTop: '12px' }}
                                    onClick={handleClose}
                                >
                                    取消
                                </button>
                            )}

                            {oauthStatus && <div className="oauth-status">{oauthStatus}</div>}
                            {authLink?.provider === 'openai' && <OAuthLink url={authLink.url} error={linkCopyError}
                                copying={copyingLink} onCopy={() => void copyPreparedLink(authLink.url, linkGeneration.current)} />}
                            {error && <div className="error-message" style={{ marginTop: '16px' }}>{error}</div>}

                            <div style={{ marginTop: '16px', fontSize: '12px', color: 'var(--text-tertiary)', textAlign: 'center' }}>
                                {proxyNodes.length > 0
                                    ? '复制链接时，请粘贴到走同一节点的浏览器里打开。'
                                    : '授权将在你系统的默认浏览器中完成，安全可信。'}
                            </div>

                            {!showPasteInput ? (
                                <button
                                    className="btn btn-ghost btn-full"
                                    style={{ marginTop: '12px', fontSize: '12px' }}
                                    onClick={() => setShowPasteInput(true)}
                                    type="button"
                                >
                                    浏览器没跳回来？手动粘贴回调链接
                                </button>
                            ) : (
                                <div style={{ marginTop: '12px', textAlign: 'left' }}>
                                    <div style={{ fontSize: '12px', color: 'var(--text-secondary)', marginBottom: '6px' }}>
                                        从浏览器地址栏复制完整 URL（包含 <code>?code=...&state=...</code>）粘贴到下方：
                                    </div>
                                    <textarea
                                        className="text-input"
                                        style={{ width: '100%', minHeight: '64px', fontFamily: 'monospace', fontSize: '12px' }}
                                        value={callbackInput}
                                        onChange={e => setCallbackInput(e.target.value)}
                                        placeholder="http://localhost:1455/auth/callback?code=...&state=..."
                                        disabled={submittingCallback}
                                    />
                                    <div style={{ display: 'flex', gap: '8px', marginTop: '8px' }}>
                                        <button
                                            className="btn btn-primary"
                                            style={{ flex: 1 }}
                                            onClick={handleSubmitCallback}
                                            disabled={submittingCallback || !callbackInput.trim()}
                                            type="button"
                                        >
                                            {submittingCallback ? '提交中...' : '开始授权'}
                                        </button>
                                        <button
                                            className="btn btn-ghost"
                                            onClick={() => { setShowPasteInput(false); setCallbackInput(''); }}
                                            disabled={submittingCallback}
                                            type="button"
                                        >
                                            取消
                                        </button>
                                    </div>
                                </div>
                            )}
                        </div>
                    )}
                </div>
            </div>
        </div>
    );
}
