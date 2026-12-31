import { t, tf } from '../../shared/i18n/locale';
import { useEffect, useState } from 'react';
import { isTauri } from '@tauri-apps/api/core';
import { desktopInvoke as invoke } from '../../shared/api/desktopInvoke';
import { ConnectorIcon } from '../connectors/Connectors';
import { currentAccount, detectTitleFor, useConnectorDetect, type ChatAccount } from '../connectors/connectorDetect';
import { useTaskRuntime } from '../tasks/taskRuntime';

type HomeMode = 'new' | 'connected';
type KeyStatus = { keys?: Array<{ account: string }> };
type Settings = { connectors?: { wechat_enabled?: boolean; whatsapp_enabled?: boolean }; active_account_id?: string; chat?: { allowed_usernames?: Record<string, string[]>; sync_interval_seconds?: number }; devify?: { active_space_id?: string | null } };

type Step = { number: string; title: string; description: string; state: 'current' | 'next' | 'done' };
type Connector = { source: 'wechat' | 'whatsapp'; name: string; description: string };
const connectors: Connector[] = [
  { source: 'wechat', name: '微信', description: '读取本机微信聊天记录，也可以导入 JSON 文件' },
  { source: 'whatsapp', name: 'WhatsApp', description: '读取本机 WhatsApp 聊天记录，无需密钥' },
];

function steps(mode: HomeMode, source: string, sessions = 0, syncIntervalSeconds = 1800): Step[] {
  const current = mode === 'new' ? 0 : sessions > 0 ? 3 : 1;
  const minutes = Math.max(1, Math.round(syncIntervalSeconds / 60));
  const step = (index: number): Step['state'] => index < current ? 'done' : index === current ? 'current' : 'next';
  return [
    { number: '1', title: t("连接来源"), description: mode === 'new' ? t("选一个聊天来源，打开连接向导，按提示授权。会逐步检查权限。") : tf("已连接：{0}", source), state: step(0) },
    { number: '2', title: t("选择要备份的会话"), description: mode === 'new' ? t("在导入管理里勾选要备份的私聊和群聊，未勾选的不会导入。") : sessions ? tf("已选 {0} 个会话", sessions.toLocaleString()) : t("还没有选择会话，先去勾选要备份的聊天。"), state: step(1) },
    { number: '3', title: t("设置备份周期"), description: mode === 'new' ? t("所有平台共用一套备份设置，默认沿用当前设置。") : tf("每 {0} 分钟", minutes), state: step(2) },
    { number: '4', title: t("第一次备份"), description: mode === 'new' ? t("把已选会话的记录加密上传，完成后就能看到待办、总结和报告。") : t("完成后就能看到待办、总结和报告"), state: step(3) },
  ];
}

export function ChatLanding({ mode, source = t("微信"), sessionCount, syncIntervalSeconds, onConnect, onConnectWhatsApp, onImport, onBackup, onSchedule }: { mode: HomeMode; source?: string; sessionCount: number; syncIntervalSeconds: number; onConnect: () => void; onConnectWhatsApp: () => void; onImport: () => void; onBackup: () => void; onSchedule: () => void }) {
  const isNew = mode === 'new';
  const wechat = useConnectorDetect('wechat');
  const whatsapp = useConnectorDetect('whatsapp');
  const wechatMissing = !wechat.checking && !wechat.usable && wechat.detect;
  const whatsappMissing = !whatsapp.checking && !whatsapp.usable && whatsapp.detect;
  const needsImport = !isNew && sessionCount === 0;
  const summary = needsImport
    ? t("解密只是读出本机记录。备份哪些聊天，需要你在导入管理里勾选。")
    : tf("将备份{0}的 {1} 个会话。", source, sessionCount.toLocaleString());
  return <div className="chat-landing">
    <div className="chat-landing-inner">
      <header className="chat-landing-head">
        <p className="chat-landing-eyebrow">{isNew ? t("欢迎使用 AIMyChats") : t("还差最后一步")}</p>
        <h1>{isNew ? t("先连接一个聊天来源") : needsImport ? t("已连接，还没有选择要备份的会话") : t("已连接，还没有备份过任何内容")}</h1>
        <p>{isNew ? t("AIMyChats 在你的电脑上只读取聊天记录，加密备份后，再帮你整理成待办、总结和报告。数据留在本机，随时可以断开。") : needsImport ? t("未勾选的聊天不会导入，也不会出现在备份里。") : t("备份完成前，这里还没有可看的内容。现在做第一次备份，之后会按你设置的周期自动进行。")}</p>
      </header>

      {isNew ? <section className="chat-landing-connectors" aria-label={t("连接聊天来源")}>
        {connectors.map(connector => {
          const isWhatsApp = connector.source === 'whatsapp';
          const name = t(connector.name);
          const detect = isWhatsApp ? whatsapp : wechat;
          const canProceed = isWhatsApp ? detect.usable : detect.canProceed;
          const missing = !detect.checking && !canProceed ? detect.detect : null;
          return <article className={`chat-landing-connector${missing ? ' blocked' : ''}`} key={connector.source}>
            <ConnectorIcon name={connector.name} />
            <div>
              <h2>{name}</h2>
              {missing ? <p className="chat-landing-install"><span />{tf("{0}：{1}", detectTitleFor(name, missing.state), t(missing.message))}</p>
                : <p>{detect.checking ? tf("正在检测本机{0}…", name) : t(connector.description)}</p>}
              {missing && <p className="chat-landing-install-actions">
                <button type="button" onClick={() => void detect.recheck()}>{t("重新检查")}</button>
                {missing.state === 'not_installed' && <a href={isWhatsApp ? 'https://www.whatsapp.com/download' : 'https://pc.weixin.qq.com/'} target="_blank" rel="noreferrer">{tf("下载 {0} ↗", name)}</a>}
              </p>}
            </div>
            {isWhatsApp
              ? <button type="button" className="chat-landing-primary" onClick={onConnectWhatsApp}>{t("打开连接向导")}</button>
              : <button type="button" className="chat-landing-primary" onClick={onConnect} disabled={!detect.canProceed && isTauri()}>{t("打开连接向导")}</button>}
          </article>;
        })}
      </section> : <section className="chat-landing-first-backup">
        <p>{summary}</p>
        <div className="chat-landing-actions">{needsImport
          ? <><button type="button" className="chat-landing-primary" onClick={onImport}>{t("选择要备份的会话")}</button><button type="button" className="chat-landing-link" onClick={onSchedule}>{t("设置备份周期")}</button></>
          : <><button type="button" className="chat-landing-primary" onClick={onBackup}>{t("立即备份")}</button><button type="button" className="chat-landing-link" onClick={onImport}>{t("调整导入范围")}</button><button type="button" className="chat-landing-link" onClick={onSchedule}>{t("设置备份周期")}</button></>}</div>
      </section>}

      <section className="chat-landing-steps" aria-labelledby="chat-landing-steps-title">
        <h2 id="chat-landing-steps-title">{t("开始前的四步")}</h2>
        <ol>{steps(mode, source, sessionCount, syncIntervalSeconds).map(step => <li key={step.number} className={step.state}><span>{step.state === 'done' ? '✓' : step.number}</span><div><strong>{t(step.title)}</strong><p>{t(step.description)}</p></div></li>)}</ol>
      </section>
      <p className="chat-landing-after">{t("完成后，「聊天」这里会显示：按会话整理的聊天记录，可以搜索、查看原文。")}</p>
    </div>
  </div>;
}

export function ChatEntry({ visible, onConnect, onConnectWhatsApp, onImport, onBackup, onSchedule, onReady, onUnlock }: { visible: boolean; onConnect: () => void; onConnectWhatsApp: () => void; onImport: () => void; onBackup: () => void; onSchedule: () => void; onReady: (source: string) => void; onUnlock: () => void }) {
  const runtime = useTaskRuntime();
  const configuredKey = JSON.stringify(runtime.sources?.filter(source => source.setup_complete).map(source => source.account_id).sort() ?? null);
  const [mode, setMode] = useState<HomeMode | null>(isTauri() ? null : 'new');
  const [source, setSource] = useState<Connector['source']>('wechat');
  const [syncIntervalSeconds, setSyncIntervalSeconds] = useState(1800);
  const [sessionCount, setSessionCount] = useState(0);

  useEffect(() => {
    // The shell caches the chat entry while Settings is open. A hidden entry must not
    // redirect back to the first wizard step when its unfinished account still looks locked.
    if (!visible || !isTauri()) return;
    const configured: string[] | null = JSON.parse(configuredKey);
    if (!configured) return;
    let active = true;
    void (async () => {
      try {
        const [found, settings, keyStatus] = await Promise.all([
          invoke<ChatAccount[]>('chat_accounts'),
          invoke<Settings>('chat_display_settings'),
          invoke<KeyStatus>('wechat_key_status'),
        ]);
        if (!active) return;
        const connections = settings.connectors ?? {};
        const accounts = (found ?? []).filter(account => configured.includes(account.id)).filter(account => account.source === 'whatsapp'
          ? connections.whatsapp_enabled !== false
          : connections.wechat_enabled !== false);
        const account = currentAccount(accounts, settings.active_account_id);
        if (!account) { setMode('new'); return; }
        const interval = settings.chat?.sync_interval_seconds ?? 1800;
        setSource(account.source === 'whatsapp' ? 'whatsapp' : 'wechat');
        let sessions = 0;
        let sessionsFailed = false;
        try { sessions = (await invoke<Array<{ username: string }>>('chat_sessions', { accountId: account.id, limit: 1 })).length; } catch { sessionsFailed = true; }
        if (!active) return;
        // WhatsApp needs no key: a failed read means permissions or a new schema, not a
        // missing key, so it must never fall into the WeChat unlock wizard.
        const locked = account.source !== 'whatsapp'
          && (((account.encrypted_count ?? 0) > 0 && !(keyStatus.keys ?? []).some(key => key.account === account.id)) || sessionsFailed);
        if (locked) { onUnlock(); setMode(null); return; }
        setSyncIntervalSeconds(Math.max(60, interval));
        setSessionCount(sessions);
        if (sessions > 0) onReady(account.source ?? 'wechat');
        setMode(sessions > 0 ? null : 'connected');
      } catch {
        if (active) setMode('new');
      }
    })();
    return () => { active = false; };
  }, [visible, onReady, onUnlock, configuredKey]);

  if (!mode) return <div className="chat-landing chat-landing-checking"><div className="chat-landing-checking-card"><span className="chat-landing-checking-dot" /><p>{t("正在检查本地聊天数据…")}</p></div></div>;
  return <ChatLanding mode={mode} source={source === 'whatsapp' ? 'WhatsApp' : t("微信")} sessionCount={sessionCount} syncIntervalSeconds={syncIntervalSeconds} onConnect={onConnect} onConnectWhatsApp={onConnectWhatsApp} onImport={onImport} onBackup={onBackup} onSchedule={onSchedule} />;
}
