import { useEffect, useId, useRef, useState, type ReactNode } from 'react';
import { desktopInvoke as invoke } from '../../shared/api/desktopInvoke';
import { t, tf } from '../../shared/i18n/locale';
import { errorText } from '../../shared/i18n/errorText';
import { Icons } from '../../shared/ui/icons';
import './network-settings.css';

const MODES = {
  auto: {
    icon: Icons.networkAuto,
    label: '自动（默认）',
    hint: '官方服务优先直连，连接失败时可重试的请求会尝试系统代理。自托管服务使用系统代理。',
  },
  system_proxy: {
    icon: Icons.networkProxy,
    label: '使用系统代理',
    hint: '客户端遵循系统代理设置。',
  },
  direct: {
    icon: Icons.networkDirect,
    label: '直接连接',
    hint: '客户端不使用系统代理，但仍可能受 TUN 或 VPN 影响。',
  },
} as const;

type ConnectionMode = keyof typeof MODES;

export function ConnectionSettingsDisclosure({ open, onToggle, disabled, children }: {
  open: boolean;
  onToggle: () => void;
  disabled?: boolean;
  children: ReactNode;
}) {
  const panelId = useId();
  return <div className="auth-connection">
    <button className="auth-connection-trigger" type="button" disabled={disabled}
      aria-expanded={open} aria-controls={open ? panelId : undefined} onClick={onToggle}>
      {t('连接设置')}<span aria-hidden="true">{Icons.chevronLeft}</span>
    </button>
    {open && <div id={panelId} className="auth-connection-panel">{children}</div>}
  </div>;
}

type CheckResult =
  | { status: 'connected'; elapsed_ms: number }
  | { status: 'http'; code: number }
  | { status: 'proxy_timeout' | 'tls_timeout' | 'tls' | 'response_timeout' }
  | { status: 'timeout' | 'proxy' | 'network' | 'invalid_response' | 'unavailable' };

function describeCheck(result: CheckResult | null) {
  if (!result) return t('正在检测连接…');
  switch (result.status) {
    case 'connected':
      return result.elapsed_ms >= 2000
        ? tf('服务响应较慢 · {0} ms', result.elapsed_ms)
        : tf('服务连接正常 · {0} ms', result.elapsed_ms);
    case 'http': return tf('服务返回 HTTP {0}，请检查服务地址或稍后重试。', result.code);
    case 'proxy_timeout': return t('代理隧道建立超时，请检查代理端口或切换节点。');
    case 'tls_timeout': return t('代理已连接，但 TLS 握手超时，请切换节点或稍后重试。');
    case 'tls': return t('代理已连接，但无法建立安全连接，请检查证书或代理设置。');
    case 'response_timeout': return t('安全连接已建立，等待服务响应超时，请稍后重试。');
    case 'timeout': return t('连接超时，请检查网络或代理设置。');
    case 'proxy': return t('系统代理连接失败，请检查代理设置。');
    case 'network': return t('无法连接服务，请检查网络和服务地址。');
    case 'invalid_response': return t('服务响应异常，请确认服务地址。');
    default: return t('暂时无法检查服务连接，请稍后重试。');
  }
}

function ConnectionCheck({ disabled }: { disabled: boolean }) {
  const [result, setResult] = useState<CheckResult | null>(null);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let active = true;
    void invoke<CheckResult>('network_connection_check', { reset: attempt > 0 })
      .then(value => { if (active) setResult(value); })
      .catch(() => { if (active) setResult({ status: 'unavailable' }); });
    return () => { active = false; };
  }, [attempt]);
  const state = !result ? 'pending' : result.status !== 'connected' ? 'error'
    : result.elapsed_ms >= 2000 ? 'slow' : 'ok';
  return <div className="network-check">
    <span>{t('连接检测')}</span>
    <button type="button" disabled={disabled || !result} onClick={() => {
      setResult(null);
      setAttempt(value => value + 1);
    }}>{Icons.refresh}{t('重新检测')}</button>
    <p role="status" data-state={state}>{describeCheck(result)}</p>
  </div>;
}

export function NetworkConnectionControl({ disabled = false, compact = false, unsavedServer = false, onSavingChange }: {
  disabled?: boolean;
  compact?: boolean;
  unsavedServer?: boolean;
  onSavingChange?: (saving: boolean) => void;
}) {
  const [mode, setMode] = useState<ConnectionMode>();
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [loadAttempt, setLoadAttempt] = useState(0);
  const saveLock = useRef(false);

  useEffect(() => {
    let active = true;
    void invoke<ConnectionMode>('network_connection_get')
      .then(value => { if (active) setMode(value); })
      .catch(reason => { if (active) setError(tf('无法加载设置：{0}', errorText(reason))); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [loadAttempt]);

  async function save(next: ConnectionMode) {
    if (next === mode || saveLock.current) return;
    saveLock.current = true;
    onSavingChange?.(true);
    setSaving(true);
    setError('');
    try {
      setMode(await invoke<ConnectionMode>('network_connection_set', { mode: next }));
    } catch (reason) {
      setError(tf('无法保存网络连接设置：{0}', errorText(reason)));
    } finally {
      saveLock.current = false;
      setSaving(false);
      onSavingChange?.(false);
    }
  }

  return <div className={`network-connection${compact ? ' network-connection-compact' : ''}`}>
    <label>
      <span>{t('连接方式')}</span>
      <span className="network-connection-choice">
        {mode && <span className="network-connection-icon" aria-hidden="true">{MODES[mode].icon}</span>}
        <select value={mode ?? ''} disabled={disabled || loading || saving}
          onChange={event => void save(event.target.value as ConnectionMode)}>
          {!mode && <option value="" disabled>{loading ? t('正在加载设置…') : t('请选择连接方式')}</option>}
          {(Object.keys(MODES) as ConnectionMode[]).map(key =>
            <option key={key} value={key}>{t(MODES[key].label)}</option>)}
        </select>
      </span>
    </label>
    {saving && <p role="status">{t('正在保存…')}</p>}
    {mode && !compact && <p>{t(MODES[mode].hint)}</p>}
    {mode && (unsavedServer
      ? <p>{t('请先保存服务地址再检测。')}</p>
      : <ConnectionCheck key={mode} disabled={disabled || saving} />)}
    {error && <p className="error" role="alert">{errorText(error)}</p>}
    {!mode && !loading && <button type="button" className="auth-gate-secondary" onClick={() => {
      setLoading(true); setError(''); setLoadAttempt(attempt => attempt + 1);
    }}>{t('重新加载')}</button>}
  </div>;
}

export function NetworkSettings() {
  return <div className="settings-page settings-refreshed">
    <header className="page-head">
      <h2>{t('网络连接')}</h2>
      <p className="help">{t('选择 AIMyChats 客户端连接服务的方式。')}</p>
    </header>
    <section className="settings-group" aria-label={t('网络连接')}>
      <NetworkConnectionControl />
    </section>
    <p className="settings-footnote">{t('浏览器授权页使用浏览器自己的代理设置。')}</p>
  </div>;
}
