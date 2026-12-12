import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
    ComposedChart, Area, Bar, XAxis, YAxis, CartesianGrid, Tooltip, ResponsiveContainer, Legend,
} from 'recharts';
import './ConcurrencyPanel.css';

interface Count { key: string; count: number }

interface WindowStats {
    minutes: number;
    started: number;
    per_minute: number;
    finished: number;
    avg_duration_s: number;
    peak: number;
    errors_total: number;
    by_source: Count[];
    by_model: Count[];
    by_account: Count[];
    peak_by_source: Count[];
    errors: Count[];
    errors_by_source: Count[];
}

interface ActiveEntry {
    kind: string;
    source: string;
    client: string;
    model: string | null;
    account: string | null;
    path: string;
    age_s: number;
}

interface Snapshot {
    generated_at: number;
    active: {
        total: number;
        by_source: Count[];
        by_client: Count[];
        by_model: Count[];
        by_account: Count[];
        oldest_age_s: number;
        list: ActiveEntry[];
    };
    ws_connections: { total: number; by_source: Count[] };
    limit_queued?: number;
    windows: Record<'5m' | '15m' | '60m', WindowStats>;
    series: { minute: number; started: number; peak: number; errors: number }[];
}

type Target = 'local' | 'server';
type Span = '5m' | '15m' | '60m';

function lookup(list: Count[], key: string): number {
    return list.find(c => c.key === key)?.count ?? 0;
}

function CountTable({ title, rows, extra }: { title: string; rows: Count[]; extra?: { label: string; get: (k: string) => number }[] }) {
    return (
        <div className="cc-table-wrap">
            <h4>{title}</h4>
            {rows.length === 0 ? <div className="cc-empty">暂无</div> : (
                <table className="cc-table">
                    <thead>
                        <tr><th>名称</th><th>次数</th>{extra?.map(e => <th key={e.label}>{e.label}</th>)}</tr>
                    </thead>
                    <tbody>
                        {rows.slice(0, 12).map(r => (
                            <tr key={r.key}>
                                <td title={r.key}>{r.key}</td>
                                <td>{r.count}</td>
                                {extra?.map(e => <td key={e.label}>{e.get(r.key)}</td>)}
                            </tr>
                        ))}
                    </tbody>
                </table>
            )}
        </div>
    );
}

export function ConcurrencyPanel() {
    const [target, setTarget] = useState<Target>('local');
    const [span, setSpan] = useState<Span>('5m');
    const [snap, setSnap] = useState<Snapshot | null>(null);
    const [error, setError] = useState<string | null>(null);

    useEffect(() => {
        let alive = true;
        const load = async () => {
            try {
                const data = await invoke<Snapshot>('get_concurrency_stats', { target });
                if (alive) { setSnap(data); setError(null); }
            } catch (e) {
                if (alive) setError(String(e));
            }
        };
        load();
        const timer = setInterval(load, 5000);
        return () => { alive = false; clearInterval(timer); };
    }, [target]);

    const w = snap?.windows[span];
    const series = (snap?.series ?? []).map(m => ({
        ...m,
        label: new Date(m.minute * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }),
    }));

    return (
        <div className="stats-section concurrency-panel">
            <div className="cc-header">
                <h3>并发统计（经过本代理的在途请求）</h3>
                <div className="time-range-btns">
                    {(['local', 'server'] as Target[]).map(t => (
                        <button key={t} className={`range-btn ${target === t ? 'active' : ''}`} onClick={() => setTarget(t)}>
                            {t === 'local' ? '本机' : 'Server'}
                        </button>
                    ))}
                    <span className="cc-sep" />
                    {(['5m', '15m', '60m'] as Span[]).map(s => (
                        <button key={s} className={`range-btn ${span === s ? 'active' : ''}`} onClick={() => setSpan(s)}>
                            {s === '5m' ? '5 分钟' : s === '15m' ? '15 分钟' : '60 分钟'}
                        </button>
                    ))}
                </div>
            </div>

            {error && <div className="cc-error">读取失败：{error}</div>}

            {snap && w && (
                <>
                    <div className="stats-cards">
                        <div className="stat-card purple">
                            <div className="stat-card-value">{snap.active.total}</div>
                            <div className="stat-card-label">当前在途</div>
                        </div>
                        <div className="stat-card blue">
                            <div className="stat-card-value">{w.peak}</div>
                            <div className="stat-card-label">峰值并发（{w.minutes} 分钟）</div>
                        </div>
                        <div className="stat-card green">
                            <div className="stat-card-value">{w.per_minute}</div>
                            <div className="stat-card-label">每分钟请求（平均 {w.avg_duration_s}s）</div>
                        </div>
                        <div className="stat-card yellow">
                            <div className="stat-card-value">{w.errors_total}</div>
                            <div className="stat-card-label">上游拒绝 / 报错</div>
                        </div>
                        <div className="stat-card">
                            <div className="stat-card-value">{snap.ws_connections.total}</div>
                            <div className="stat-card-label">WebSocket 连接</div>
                        </div>
                        <div className="stat-card">
                            <div className="stat-card-value">{snap.limit_queued ?? 0}</div>
                            <div className="stat-card-label">本机排队</div>
                        </div>
                    </div>

                    <div className="cc-chart">
                        <ResponsiveContainer width="100%" height={200}>
                            <ComposedChart data={series}>
                                <CartesianGrid strokeDasharray="3 3" stroke="var(--border-color, #333)" />
                                <XAxis dataKey="label" tick={{ fontSize: 11 }} minTickGap={24} />
                                <YAxis tick={{ fontSize: 11 }} allowDecimals={false} />
                                <Tooltip />
                                <Legend />
                                <Area type="monotone" dataKey="started" name="每分钟请求" stroke="#3b82f6" fill="#3b82f6" fillOpacity={0.2} />
                                <Area type="monotone" dataKey="peak" name="峰值并发" stroke="#8b5cf6" fill="#8b5cf6" fillOpacity={0.15} />
                                <Bar dataKey="errors" name="拒绝/报错" fill="#ef4444" />
                            </ComposedChart>
                        </ResponsiveContainer>
                    </div>

                    <div className="cc-grid">
                        <CountTable
                            title={`按来源（${w.minutes} 分钟）`}
                            rows={w.by_source}
                            extra={[
                                { label: '峰值', get: k => lookup(w.peak_by_source, k) },
                                { label: '拒绝', get: k => lookup(w.errors_by_source, k) },
                                { label: '在途', get: k => lookup(snap.active.by_source, k) },
                            ]}
                        />
                        <CountTable title={`错误码（${w.minutes} 分钟）`} rows={w.errors} />
                        <CountTable title={`按模型（${w.minutes} 分钟）`} rows={w.by_model} />
                        <CountTable title={`按账号（${w.minutes} 分钟）`} rows={w.by_account} />
                        <CountTable title="当前在途：来源 · 客户端" rows={snap.active.by_client} />
                        <CountTable title="当前在途：账号" rows={snap.active.by_account} />
                    </div>

                    {snap.active.list.length > 0 && (
                        <div className="cc-table-wrap">
                            <h4>在途明细（最久的在前，最多 60 条）</h4>
                            <table className="cc-table">
                                <thead>
                                    <tr><th>类型</th><th>来源</th><th>客户端</th><th>模型</th><th>账号</th><th>已持续</th></tr>
                                </thead>
                                <tbody>
                                    {snap.active.list.map((e, i) => (
                                        <tr key={i}>
                                            <td>{e.kind === 'ws' ? 'WS 轮次' : 'HTTP'}</td>
                                            <td>{e.source}</td>
                                            <td>{e.client}</td>
                                            <td>{e.model ?? '—'}</td>
                                            <td>{e.account ?? '—'}</td>
                                            <td>{e.age_s}s</td>
                                        </tr>
                                    ))}
                                </tbody>
                            </table>
                        </div>
                    )}
                </>
            )}
        </div>
    );
}
