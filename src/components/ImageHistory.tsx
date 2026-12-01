import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { save } from '@tauri-apps/plugin-dialog';
import { writeTextFile } from '@tauri-apps/plugin-fs';
import { formatPlanLabel } from '../utils/planLabel';
import './ImageHistory.css';

interface DailyRow {
    day: string; account_id: string; account_name: string; plan: string;
    attempts: number; successes: number; images: number; imported_images: number;
    rate_limits: number; capacity: number; errors: number; unknown: number; pending: number; local_blocks: number;
    last_reset_at?: number | null; last_limit_window_minutes?: number | null;
    total_duration_ms: number; timed_successes: number;
}
interface ImageEvent {
    event_id: string; timestamp: number; request_id: string; attempt_id: string;
    account_id: string; account_name: string; plan: string; model: string;
    operation: string; outcome: string; images: number; status?: number | null;
    duration_ms?: number | null; resets_at?: number | null; limit_window_minutes?: number | null;
    task_id?: string | null; quality?: string | null; size?: string | null; source: string;
}
interface Report { timezone: string; from_day: string; rows: DailyRow[]; recent: ImageEvent[]; sources: string[]; warnings: string[]; remote_cached_at?: number | null }
const outcomes: Record<string, string> = {
    success: '成功', rate_limited: '图片撞限', capacity: '全局过载',
    unknown: '结果未知', http_error: '请求错误', legacy_success: '历史导入',
    local_block: '冷却拦截',
};
const time = (ts?: number | null) => ts ? new Intl.DateTimeFormat('zh-CN', {
    timeZone: 'Asia/Taipei', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false,
}).format(new Date(ts * 1000)) : '—';
const csv = (value: unknown) => {
    let text = String(value ?? '');
    if (/^[=+@\-]/.test(text)) text = `'${text}`;
    return `"${text.replace(/"/g, '""')}"`;
};

export function ImageHistory({ accounts = [] }: { accounts?: { id: string; name: string; plan?: string }[] }) {
    const [days, setDays] = useState(7);
    const [account, setAccount] = useState('');
    const [report, setReport] = useState<Report | null>(null);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState('');
    const [tab, setTab] = useState<'daily' | 'events'>('daily');
    const generation = useRef(0);
    const refresh = useCallback(async () => {
        const current = ++generation.current;
        setBusy(true); setError('');
        try {
            const result = await invoke<Report>('get_image_history', { days, accountId: account || null });
            if (current === generation.current) setReport(result);
        }
        catch (e) { if (current === generation.current) setError(String(e)); }
        finally { if (current === generation.current) setBusy(false); }
    }, [days, account]);
    useEffect(() => { void refresh(); }, [refresh]);
    const options = useMemo(() => {
        const rows = new Map<string, { name: string; plan?: string }>();
        accounts.forEach(a => rows.set(a.id, { name: a.name, plan: a.plan }));
        report?.rows.forEach(row => { if (row.account_id) rows.set(row.account_id, { name: row.account_name, plan: row.plan }); });
        return [...rows.entries()].sort((a, b) => a[1].name.localeCompare(b[1].name) || a[0].localeCompare(b[0]));
    }, [report, accounts]);
    const rows = useMemo(() => report?.rows.filter(row => !account || row.account_id === account) ?? [], [report, account]);
    const events = useMemo(() => report?.recent.filter(row => !account || row.account_id === account) ?? [], [report, account]);
    const totals = useMemo(() => rows.reduce((total, r) => ({
        images: total.images + r.images, attempts: total.attempts + r.attempts,
        limits: total.limits + r.rate_limits, errors: total.errors + r.errors + r.unknown,
        imported: total.imported + r.imported_images,
    }), { images: 0, attempts: 0, limits: 0, errors: 0, imported: 0 }), [rows]);
    const unavailable = !!error || (!!report?.warnings.length && !report.sources.some(s => s === 'mini_mac' || s === 'mini_mac_cache') && !rows.length);
    const metric = (n: number) => !report || unavailable ? '—' : n.toLocaleString();
    const exportCsv = async () => {
        try {
            const path = await save({ defaultPath: 'image-generation-daily.csv', filters: [{ name: 'CSV', extensions: ['csv'] }] });
            if (!path) return;
            const header = ['day_Asia_Taipei', 'account_id', 'account_name', 'plan', 'images', 'success_calls', 'upstream_attempts', 'image_429', 'local_blocks', 'capacity', 'errors', 'unknown', 'unfinished', 'imported_images', 'last_reset_at'];
            const body = rows.map(r => [r.day, r.account_id, r.account_name, r.plan, r.images, r.successes, r.attempts, r.rate_limits, r.local_blocks, r.capacity, r.errors, r.unknown, r.pending, r.imported_images, r.last_reset_at ?? '']);
            await writeTextFile(path, '\uFEFF' + [header, ...body].map(row => row.map(csv).join(',')).join('\n'));
        } catch (e) { setError(String(e)); }
    };
    return <section className="image-history">
        <header className="image-history-header"><div><h2>生图日志</h2><p>按账号回查每天的成功图片、请求与限额事件</p></div>
            <div className="image-history-controls">
                <select aria-label="统计天数" value={days} onChange={e => setDays(Number(e.target.value))}>
                    <option value={1}>今天</option><option value={7}>近7天</option><option value={30}>近30天</option><option value={90}>近90天</option>
                </select>
                <select aria-label="筛选账号" value={account} onChange={e => setAccount(e.target.value)}><option value="">全部账号</option>
                    {options.map(([id, source]) => <option key={id} value={id}>{source.name} · {formatPlanLabel(source.plan) || 'UNKNOWN'} · {id.slice(0, 8)}</option>)}</select>
                <button onClick={() => void refresh()} disabled={busy}>{busy ? '加载中...' : '刷新'}</button>
                <button onClick={() => void exportCsv()} disabled={!rows.length}>导出 CSV</button>
            </div>
        </header>
        <div className="image-history-note">自然日按台北时间 UTC+8 统计。成功图片按实际返回张数计；失败重试不计图片，但计请求。历史导入仅补成功张数，不推测过去的撞限次数。</div>
        {error && <p role="alert" className="image-history-warning">{error}</p>}
        {!!report?.warnings.length && <p role="status" className="image-history-warning">{report.warnings.join(' · ')}</p>}
        <div className="image-history-totals">
            <div><span>成功图片</span><strong>{metric(totals.images)}</strong></div>
            <div><span>上游请求</span><strong>{metric(totals.attempts)}</strong></div>
            <div><span>图片撞限</span><strong>{metric(totals.limits)}</strong></div>
            <div><span>错误与未知</span><strong>{metric(totals.errors)}</strong></div>
            <div><span>其中历史导入</span><strong>{metric(totals.imported)}</strong></div>
        </div>
        <div className="image-history-tabs"><button className={tab === 'daily' ? 'active' : ''} onClick={() => setTab('daily')}>按天与账号</button>
            <button className={tab === 'events' ? 'active' : ''} onClick={() => setTab('events')}>最近明细</button>
            <span>{report?.sources.includes('mini_mac_cache') ? <>Mini Mac 缓存 · {time(report.remote_cached_at)}</> : report?.sources.includes('mini_mac') ? '本机 + Mini Mac' : '本机记录'}</span></div>
        {tab === 'daily' ? <div className="image-history-table"><table><thead><tr>
            <th>日期</th><th>账号</th><th>套餐</th><th>成功图片</th><th>成功调用</th><th>上游请求</th><th>撞限</th><th>冷却拦截</th><th>过载</th><th>错误</th><th>未知</th><th>未结束</th><th>最后限额恢复</th>
        </tr></thead><tbody>{rows.map(row => <tr key={`${row.day}:${row.account_id}`}>
            <td>{row.day}</td><td title={row.account_id}>{row.account_name}<small>{row.account_id.slice(0, 8)}</small></td><td><span className="image-history-plan">{formatPlanLabel(row.plan) || 'UNKNOWN'}</span></td>
            <td className="image-history-count">{row.images}{row.imported_images > 0 && <small title="已包含在成功图片总数内">含导入 {row.imported_images}</small>}</td>
            <td>{row.successes}</td><td>{row.attempts}</td><td className={row.rate_limits ? 'image-history-limit' : ''}>{row.rate_limits}</td>
            <td>{row.local_blocks}</td><td>{row.capacity}</td><td>{row.errors}</td><td>{row.unknown}</td><td title="包含尚未结束或进程意外退出后未收到结果的请求">{row.pending}</td>
            <td title={row.last_limit_window_minutes ? `${row.last_limit_window_minutes} min` : ''}>{time(row.last_reset_at)}</td>
        </tr>)}</tbody></table>{!rows.length && <p className="image-history-empty">{busy ? '正在同步生图记录…' : unavailable ? '数据暂时不可用，不代表没有生成图片。' : '暂无生图记录，经过 Switcher 的图片请求会自动记录。'}</p>}</div>
            : <div className="image-history-table"><table><thead><tr><th>时间</th><th>账号</th><th>套餐</th><th>结果</th><th>张数</th><th>HTTP</th><th>耗时</th><th>模型与规格</th><th>恢复时间</th><th>请求与任务</th></tr></thead>
                <tbody>{events.map(e => <tr key={e.event_id}><td>{time(e.timestamp)}</td><td title={e.account_id}>{e.account_name}<small>{e.account_id.slice(0, 8)}</small></td><td><span className="image-history-plan">{formatPlanLabel(e.plan) || 'UNKNOWN'}</span></td>
                    <td>{outcomes[e.outcome] ?? e.outcome}</td><td>{e.images}</td><td>{e.status ?? '—'}</td><td>{e.duration_ms != null ? `${(e.duration_ms / 1000).toFixed(1)}s` : '—'}</td>
                    <td>{e.model || '—'}<small>{[e.operation, e.quality, e.size].filter(Boolean).join(' · ')}</small></td><td>{time(e.resets_at)}</td>
                    <td title={e.request_id}>{e.request_id.slice(0, 8) || '—'}<small>{e.task_id || ''}</small></td></tr>)}</tbody></table>
                {!events.length && <p className="image-history-empty">暂无请求明细</p>}<p className="image-history-note">明细显示所选范围最近200条结束事件；按天汇总包含范围内全部记录。</p>
            </div>}
        <footer className="image-history-note">日志按天持久保存于 ~/.codex-switcher/image-history/，不会随24小时计数清空。仅统计经过这套代理的请求；不记录提示词、参考图片或认证凭据。</footer>
    </section>;
}
