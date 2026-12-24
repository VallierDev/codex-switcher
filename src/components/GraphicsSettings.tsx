import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { RefreshCw } from 'lucide-react';

export interface GraphicsStatus {
    enabled: boolean;
    recovered: boolean;
    cpu_requested: boolean | null;
}

export function applyGraphics(status: GraphicsStatus) {
    document.documentElement.toggleAttribute('data-simple-graphics', status.enabled);
}

export function GraphicsSettings() {
    const [status, setStatus] = useState<GraphicsStatus>();
    const [busy, setBusy] = useState(true);
    const [error, setError] = useState(false);

    const load = async () => {
        setBusy(true);
        try {
            const next = await invoke<GraphicsStatus>('get_graphics_status');
            applyGraphics(next);
            setStatus(next);
            setError(false);
        } catch {
            setError(true);
        } finally {
            setBusy(false);
        }
    };

    useEffect(() => {
        void load();
        const fromTray = (event: Event) => {
            setStatus((event as CustomEvent<GraphicsStatus>).detail);
            setError(false);
        };
        window.addEventListener('graphics-changed', fromTray);
        return () => window.removeEventListener('graphics-changed', fromTray);
    }, []);

    const toggle = async (enabled: boolean) => {
        if (!status || busy) return;
        setBusy(true);
        try {
            const next = await invoke<GraphicsStatus>('set_graphics_compatibility', { enabled });
            applyGraphics(next);
            setStatus(next);
            setError(false);
        } catch {
            setError(true);
        } finally {
            setBusy(false);
        }
    };

    return <div className="setting-item graphics-settings">
        <div className="setting-info" id="graphics-info">
            <span className="setting-label">图形兼容模式</span>
            <span className="setting-desc">如果滚动或移动鼠标时出现闪烁、色块或残影，请尝试开启此选项。</span>
            {status && (status.cpu_requested === null
                ? <span className="setting-desc">简化边框、阴影和过渡效果，保留系统的硬件加速设置。</span>
                : <span className="setting-desc">立即简化界面效果。下次启动时，将在支持的系统上使用 CPU 绘制界面，可能增加 CPU 占用。</span>)}
            {status && status.cpu_requested !== null && <span className="setting-desc">如果窗口黑屏，可在系统托盘的“恢复界面”菜单中为下次启动选择模式。</span>}
            {status?.recovered && <span className="setting-desc" role="status">界面多次崩溃后已自动切换模式。再次手动选择模式前不会自动切换。</span>}
            {error && <span className="setting-desc" role="alert">
                {status ? '无法保存图形设置。' : '无法读取图形设置。'}
            </span>}
            {status && <span className="setting-desc" role="status">
                {status.cpu_requested
                    ? (status.enabled ? '已为本次运行请求 CPU 绘制。' : '下次启动时将恢复默认渲染方式。')
                    : (status.enabled ? '已简化界面效果。' : '自动保存在本机，不会重启代理。')}
            </span>}
        </div>
        {error && !status && <button className="action-button" type="button" aria-label="重试" disabled={busy}
            onClick={() => void load()}><RefreshCw size={14} /></button>}
        <label className="toggle">
            <input type="checkbox" aria-label="图形兼容模式" aria-describedby="graphics-info"
                checked={status?.enabled ?? false} disabled={busy || !status}
                onChange={event => void toggle(event.target.checked)} />
            <span className="toggle-slider"></span>
        </label>
    </div>;
}
