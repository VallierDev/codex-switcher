import { useEffect, useId, useMemo, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { Folder, Images, RefreshCw } from 'lucide-react';
import './ToolPreviews.css';

export interface PreviewSettings {
    enabled: boolean;
    all_chats: boolean;
    show_archived: boolean;
    chat_ids: string[];
    projects: string[];
    extra_homes: string[];
    max_edge: number;
    quality: number;
    keep_recent: number;
}

interface Chat { id: string; name: string; project: string | null; index_only: boolean; archived: boolean; profiles: string[] }

interface Discovery {
    chats: Chat[];
    profiles: string[];
    profile_found: boolean;
    unreadable: boolean;
    missing_homes: string[];
}

const historyHint = 'Switcher 找到了聊天名称和 ID，但在已检查的目录中未找到聊天记录文件。仍可选择此聊天。只要 Codex 通过代理发送该聊天的 ID，就能识别它并应用图像优化设置。';
const folderName = (path: string) => path.split(/[\\/]/).filter(Boolean).pop() || path;

const defaults: PreviewSettings = {
    enabled: false, all_chats: false, show_archived: false, chat_ids: [], projects: [], extra_homes: [],
    max_edge: 1920, quality: 90, keep_recent: 0,
};

export function ToolPreviews({ value = defaults, proxyEnabled, onChange }: {
    value?: PreviewSettings;
    proxyEnabled: boolean;
    onChange: (value: PreviewSettings) => void;
}) {
    const historyHintId = useId();
    const [discovery, setDiscovery] = useState<Discovery>();
    const chats = useMemo(() => discovery?.chats ?? [], [discovery]);
    const [query, setQuery] = useState('');
    const [projects, setProjects] = useState(false);
    const [loading, setLoading] = useState(false);
    const [failed, setFailed] = useState(false);
    const [revision, setRevision] = useState(0);
    const scoped = value.enabled && !value.all_chats;
    const change = (patch: Partial<PreviewSettings>) => onChange({ ...value, ...patch });
    const field = projects ? 'projects' : 'chat_ids';
    const chosen = value[field];
    const selected = useMemo(() => new Set(chosen), [chosen]);

    useEffect(() => {
        if (!scoped) return;
        let active = true;
        setLoading(true);
        setDiscovery(undefined);
        setFailed(false);
        invoke<Discovery>('list_preview_chats', { extraHomes: value.extra_homes })
            .then(rows => { if (active) setDiscovery(rows); })
            .catch(() => { if (active) setFailed(true); })
            .finally(() => { if (active) setLoading(false); });
        return () => { active = false; };
    }, [scoped, revision, value.extra_homes]);

    const addHome = async () => {
        try {
            const path = await open({ directory: true, multiple: false });
            if (path && !value.extra_homes.includes(path)) change({ extra_homes: [...value.extra_homes, path] });
        } catch { setFailed(true); }
    };

    const archived = useMemo(() => new Set(chats.filter(c => c.archived).map(c => c.id.toLowerCase())), [chats]);
    const hiddenSelected = !projects && !value.show_archived
        ? chosen.filter(id => archived.has(id.toLowerCase())).length : 0;
    const indexOnly = useMemo(() => new Set(chats.filter(c => c.index_only).map(c => c.id)), [chats]);
    const profiles = discovery?.profiles ?? [];
    const sources = useMemo(() => {
        const folders = new Map<string, Set<string>>();
        const projectsById = new Map<string, string>();
        for (const chat of chats) {
            if (chat.project) projectsById.set(chat.id, chat.project);
            const key = projects ? chat.project : chat.id;
            if (!key) continue;
            const paths = folders.get(key) ?? new Set<string>();
            for (const home of chat.profiles ?? []) paths.add(home);
            folders.set(key, paths);
        }
        return { folders, projectsById };
    }, [chats, projects]);
    const options = useMemo(() => {
        const map = new Map<string, string>();
        for (const chat of chats) {
            if (projects) {
                if (chat.project) map.set(chat.project, '');
            } else {
                map.set(chat.id, chat.name || chat.project || '');
            }
        }
        // Keep unavailable selections removable and allow pasting a full ID.
        for (const key of chosen) if (!map.has(key)) map.set(key, '');
        const q = query.trim().toLowerCase();
        if (!projects && /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(q) &&
            !map.has(q) && !chats.some(chat => chat.id.toLowerCase() === q)) {
            map.set(q, '');
        }
        // Filter after merging saved and pasted IDs so neither can bring hidden rows back.
        return [...map].filter(([key, name]) => {
            if (!projects && !value.show_archived && archived.has(key.toLowerCase())) return false;
            return !q || [name, key, sources.projectsById.get(key) ?? '', ...sources.folders.get(key) ?? []]
                .some(text => text.toLowerCase().includes(q));
        }).sort(([a], [b]) => Number(selected.has(b)) - Number(selected.has(a)));
    }, [chats, chosen, selected, projects, query, sources, archived, value.show_archived]);

    const setVisible = (checked: boolean) => {
        const next = new Set(selected);
        for (const [key] of options) {
            if (checked) next.add(key);
            else next.delete(key);
        }
        change({ [field]: [...next] });
    };

    return <div className="settings-section tool-previews">
        <h3><Images size={16} /> 图像优化</h3>
        <div className="setting-item preview-main">
            <div className="setting-info">
                <span className="setting-label">发送时优化图像</span>
                <span className="setting-desc">压缩 Codex 在工作过程中获取的图像副本，节省流量。</span>
                <span className="setting-desc">仅对通过本地代理发送的请求生效。原图和您添加的附件保持不变。</span>
            </div>
            <label className="toggle">
                <input type="checkbox" aria-label="发送时优化图像" checked={value.enabled}
                    onChange={e => change({ enabled: e.target.checked })} />
                <span className="toggle-slider" />
            </label>
            <details className="preview-help">
                <summary>哪些错误可以尝试通过图像优化来解决？</summary>
                <div className="setting-desc">
                    <strong translate="no">HTTP 413 (Payload Too Large) · WebSocket 1009 (Message Too Big)</strong>
                    <p>如果服务器因请求或消息过大而拒绝接收，压缩图像有助于将大小控制在限制以内。</p>
                    <strong translate="no">Connection reset · stream disconnected · timeout</strong>
                    <p>如果发送大图时经常超时或断开连接，可以尝试启用此选项。这些错误也可能有其他原因。</p>
                    <p>如果请求在传入 Switcher 时就超过了本地大小限制，Switcher 无法先压缩图像。</p>
                </div>
            </details>
        </div>
        {value.enabled && <>
            {!proxyEnabled && <p className="setting-desc" role="status">本地代理已关闭。启用代理并让 Codex 通过它发送请求后，此设置才会生效。</p>}
            <div className="setting-item sub-item preview-scope">
                <label className="preview-row">
                    <span className="setting-label">应用范围</span>
                    <select className="select-input" value={value.all_chats ? 'all' : 'selected'}
                        onChange={e => change({ all_chats: e.target.value === 'all' })}>
                        <option value="selected">指定聊天和项目</option>
                        <option value="all">所有聊天</option>
                    </select>
                </label>
                {value.all_chats && <span className="setting-desc">应用于所有兼容请求，无需读取聊天列表或识别聊天 ID。</span>}
                {scoped && <>
                    <div className="preview-filters">
                        <button type="button" aria-pressed={!projects} onClick={() => { setProjects(false); setQuery(''); }}>
                            <span>聊天</span> · {value.chat_ids.length}
                        </button>
                        <button type="button" aria-pressed={projects} onClick={() => { setProjects(true); setQuery(''); }}>
                            <span>项目</span> · {value.projects.length}
                        </button>
                        <button type="button" disabled={loading} onClick={() => setRevision(x => x + 1)}
                            aria-label="刷新聊天列表" title="刷新聊天列表"><RefreshCw size={14} /></button>
                    </div>
                    {profiles.length > 1 && <details>
                        <summary><span>已找到的配置目录</span> · {profiles.length}</summary>
                        {profiles.map((path, i) => <div key={path} translate="no">{i + 1} · {path}</div>)}
                    </details>}
                    <input type="search" value={query} onChange={e => setQuery(e.target.value)}
                        aria-label={projects ? '搜索项目路径' : '搜索聊天名称或粘贴 ID'}
                        placeholder={projects ? '搜索项目路径' : '搜索聊天名称或粘贴 ID'} />
                    {failed && <span className="setting-desc" role="alert">无法读取聊天列表，请刷新或粘贴聊天 ID。</span>}
                    {discovery?.unreadable && <span className="setting-desc" role="alert">部分记录无法读取。请检查目录和访问权限，或手动粘贴聊天 ID。</span>}
                    {discovery && !discovery.unreadable && !chats.length && <span className="setting-desc">
                        {discovery.profile_found ? '暂无聊天。创建第一个聊天后，请刷新列表。' : '未找到 Codex 配置。首次使用时，请先创建聊天再刷新，或添加配置目录。'}
                    </span>}
                    {discovery?.missing_homes.map(path => <span key={path} className="setting-desc" role="alert">
                        <span translate="no">{path}</span> <span>未找到聊天数据，请检查目录。</span>
                    </span>)}
                    <div className="preview-bulk">
                        <button type="button" disabled={loading || options.every(([key]) => selected.has(key))}
                            onClick={() => setVisible(true)}>
                            {query.trim() ? '全选搜索结果' : '全选'}
                        </button>
                        <button type="button" disabled={loading || !options.some(([key]) => selected.has(key))}
                            onClick={() => setVisible(false)}>
                            {query.trim() ? '取消选中搜索结果' : '取消全选'}
                        </button>
                        {!projects && <label className="preview-archive-filter">
                            <input type="checkbox" checked={value.show_archived ?? false}
                                onChange={e => change({ show_archived: e.target.checked })} />
                            <span>显示已存档的聊天</span>
                            {hiddenSelected > 0 && <small>
                                <span>已选存档聊天</span> · {hiddenSelected}
                            </small>}
                        </label>}
                    </div>
                    <div className="preview-list" aria-busy={loading}>
                        {!loading && options.map(([key, name]) => {
                            const isArchived = !projects && archived.has(key.toLowerCase());
                            const project = !projects && sources.projectsById.get(key);
                            const missingHistory = !projects && !isArchived && indexOnly.has(key);
                            return <label key={key}>
                                <input type="checkbox" checked={selected.has(key)}
                                    aria-describedby={missingHistory ? historyHintId : undefined}
                                    onChange={e => change({
                                        [field]: e.target.checked ? [...chosen, key] : chosen.filter(id => id !== key),
                                    })} />
                                <span className="preview-name" translate="no">
                                    <span title={name || key}>{name || key}</span>
                                    {name && <small>
                                        {project && <><span title={project}>{folderName(project)}</span> · </>}
                                        <span title={key}>{key}</span>
                                    </small>}
                                </span>
                                {profiles.length > 1 && <span className="preview-origins" translate="no">
                                    {[...sources.folders.get(key) ?? []].map(path =>
                                        <span key={path} title={path}>
                                            <Folder size={12} aria-hidden="true" />
                                            {profiles.indexOf(path) + 1} · <bdi>{folderName(path)}</bdi>
                                        </span>)}
                                </span>}
                                {isArchived && <small className="preview-index-note preview-archived">已存档</small>}
                                {missingHistory && <small className="preview-index-note preview-history-note"
                                    title={historyHint}>未找到本地聊天记录</small>}
                            </label>;
                        })}
                        {(loading || (!options.length && chats.length > 0)) && <span className="setting-desc">{loading
                            ? '正在读取聊天…' : projects && !query ? '未找到项目路径。请按聊天名称或 ID 选择。' : '未找到匹配项'}</span>}
                    </div>
                    <span className="setting-desc preview-history-hint" id={historyHintId}>{historyHint}</span>
                    <details>
                        <summary>其他 Codex 配置目录</summary>
                        <p className="setting-desc">自动查找 CODEX_HOME、~/.codex 和 Switcher 的独立配置。如果 IDE 使用其他目录，请选择包含 sessions 或 session_index.jsonl 的文件夹。</p>
                        {value.extra_homes.map(path => <div key={path} className="preview-filters">
                            <span translate="no">{path}</span>
                            <button type="button" onClick={() => change({ extra_homes: value.extra_homes.filter(p => p !== path) })}>移除目录</button>
                        </div>)}
                        <div className="preview-filters">
                            <button type="button" onClick={addHome}>添加配置目录</button>
                        </div>
                    </details>
                    <span className="setting-desc">{projects
                        ? '项目包含在该目录中启动的所有聊天，包括新聊天。'
                        : '按聊天 ID 匹配，重命名后仍然有效。'}</span>
                    <span className="setting-desc">无法匹配所选聊天或项目时，发送原图。</span>
                    {!value.chat_ids.length && !value.projects.length &&
                        <span className="setting-desc" role="status">尚未选择聊天或项目，不会压缩任何图片。</span>}
                </>}
            </div>
            <div className="setting-item sub-item preview-scope">
                <label className="preview-row">
                    <span className="setting-label">目标长边（像素）</span>
                    <select className="select-input" value={value.max_edge}
                        onChange={e => change({ max_edge: Number(e.target.value) })}>
                        {[1280, 1600, 1920, 2560].map(n => <option key={n}>{n}</option>)}
                    </select>
                </label>
                <label className="preview-row">
                    <span className="setting-label">JPEG 质量</span>
                    <span className="preview-range">
                        <input type="range" min={85} max={95} step={5} value={value.quality}
                            onChange={e => change({ quality: Number(e.target.value) })} />
                        <output>{value.quality}%</output>
                    </span>
                </label>
                <label className="preview-row">
                    <span className="setting-label">每次请求保留原图的数量（从最新的图像算起）</span>
                    <select className="select-input" value={value.keep_recent}
                        onChange={e => change({ keep_recent: Number(e.target.value) })}>
                        {[0, 1, 2, 3, 5, 10].map(n => <option key={n}>{n}</option>)}
                    </select>
                </label>
                <span className="setting-desc">为保持文字清晰，窄图和长图可能超过目标尺寸。检查细节时可保留最近的原图。</span>
            </div>
        </>}
    </div>;
}
