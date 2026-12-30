import { isTauri } from '@tauri-apps/api/core';
import { onOpenUrl } from '@tauri-apps/plugin-deep-link';
import { useCallback, useEffect, useRef, useState } from 'react';
import { desktopInvoke as invoke } from '../../../shared/api/desktopInvoke';
import { isWechatShareLink } from '../../../shared/api/wechatShareLink';
import { errorText } from '../../../shared/i18n/errorText';
import { t, tf } from '../../../shared/i18n/locale';
import { toast } from '../../../shared/ui/toast';
import './wechat-share-import.css';

type Review = {
  id: string;
  fingerprint: string | null;
  text: string;
  images: number;
  skipped: number;
  problem: string | null;
};
type Targets = {
  service: string;
  generation: string;
};
type Submission = { detail_url: string; status: string; local_warning?: string };
type Auth = { signedIn: boolean; authVersion: number; accountName: string };

export function WeChatShareImport(auth: Auth) {
  const [review, setReview] = useState<Review | null>(null);
  const [hidden, setHidden] = useState(false);
  const request = useRef(0);
  const inspect = useCallback(async (replace = false, wake = false) => {
    const version = ++request.current;
    try {
      const next = await invoke<Review | null>('wechat_share_review');
      if (request.current === version) setReview(current => replace ? next : current ?? next);
    } catch (reason) {
      if (request.current === version && wake) toast(errorText(reason));
    }
  }, []);

  useEffect(() => {
    if (!isTauri()) return;
    let live = true;
    let unlisten: (() => void) | undefined;
    const check = () => { void inspect(); };
    window.addEventListener('focus', check);
    // The inbox is durable: a cold launch may finish before the event listener exists.
    void onOpenUrl(urls => {
      if (!live || !urls.some(isWechatShareLink)) return;
      setHidden(false);
      void inspect(false, true);
    }).then(stop => { if (live) { unlisten = stop; check(); } else stop(); }).catch(() => { if (live) check(); });
    return () => {
      live = false;
      request.current += 1;
      unlisten?.();
      window.removeEventListener('focus', check);
    };
  }, [inspect]);

  useEffect(() => { if (auth.signedIn) setHidden(false); }, [auth.signedIn, auth.authVersion]);
  if (!review || hidden) return null;
  return <ShareReview key={review.id} {...auth} review={review}
    onLater={() => setHidden(true)} onFinish={() => { setReview(null); void inspect(true); }} />;
}

function ShareReview({ review, signedIn, authVersion, accountName, onLater, onFinish }:
  Auth & { review: Review; onLater: () => void; onFinish: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const action = useRef(false);
  const [busy, setBusy] = useState(false);
  const [targets, setTargets] = useState<{ version: number; value: Targets } | null>(null);
  const [recheck, setRecheck] = useState(0);
  const [error, setError] = useState('');
  const [imageIndex, setImageIndex] = useState(review.images > 0 ? 0 : -1);
  const [image, setImage] = useState('');
  const [imageError, setImageError] = useState('');
  const [imageReady, setImageReady] = useState(false);
  const [imageAttempt, setImageAttempt] = useState(0);
  const [submitted, setSubmitted] = useState<Submission | null>(null);
  const incomplete = review.skipped > 0;
  const imageUnavailable = review.images > 0 && (!imageReady || !!imageError);
  const destination = signedIn && targets?.version === authVersion ? targets.value : null;

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);
  useEffect(() => {
    if (!signedIn || !review.fingerprint || submitted) return;
    let live = true;
    setError('');
    setTargets(null);
    void invoke<Targets>('wechat_share_targets').then(value => {
      if (live) setTargets({ version: authVersion, value });
    }).catch(reason => { if (live) setError(errorText(reason)); });
    return () => { live = false; };
  }, [review.fingerprint, signedIn, authVersion, recheck, submitted]);
  useEffect(() => {
    if (imageIndex < 0 || !review.fingerprint || submitted) return;
    let live = true;
    setImage('');
    setImageError('');
    setImageReady(false);
    void invoke<string>('wechat_share_image', { id: review.id, fingerprint: review.fingerprint, index: imageIndex })
      .then(value => { if (live) setImage(value); })
      .catch(reason => { if (live) setImageError(errorText(reason)); });
    return () => { live = false; };
  }, [imageIndex, imageAttempt, review, submitted]);

  async function finish(confirm: boolean) {
    if (action.current) return;
    if (submitted) { onFinish(); return; }
    if (confirm && (!destination || incomplete || imageUnavailable || !review.fingerprint)) return;
    action.current = true;
    setBusy(true);
    setError('');
    try {
      if (confirm && destination) {
        setSubmitted(await invoke<Submission>('wechat_share_submit', {
          id: review.id, fingerprint: review.fingerprint, generation: destination.generation,
        }));
      } else {
        await invoke('wechat_share_discard', { id: review.id });
        onFinish();
      }
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      action.current = false;
      setBusy(false);
    }
  }

  return <dialog ref={dialog} className="wechat-share-dialog" aria-labelledby="wechat-share-title"
    aria-describedby="wechat-share-description" onCancel={event => { event.preventDefault(); void finish(false); }}>
    <header className="wechat-share-header">
      <h2 id="wechat-share-title">{submitted ? t('总结结果') : t('微信分享导入')}</h2>
      <p id="wechat-share-description">{submitted
        ? t('请在浏览器中使用提交总结的同一账号登录，才能查看详情。')
        : t('预览从微信分享的内容，确认后提交总结。')}</p>
    </header>
    <div className="wechat-share-body">
      {submitted ? <>
        <p className="wechat-share-result" role={submitted.status === 'failed' ? 'alert' : 'status'}>{submitted.status === 'success'
          ? t('总结已完成，可查看摘要和待办。')
          : submitted.status === 'failed'
            ? t('总结未完成，请打开详情查看原因或重试。')
            : t('已提交总结，请在详情页查看处理进度。')}</p>
        {submitted.local_warning && <p className="wechat-share-notice" role="alert">{errorText(submitted.local_warning)}</p>}
      </> : <>
        {review.problem ? <p className="wechat-share-notice" role="alert">{errorText(review.problem)}</p> : <>
          <div className={review.images ? 'wechat-share-preview with-images' : 'wechat-share-preview'}>
            <section className="wechat-share-card" aria-labelledby="wechat-share-preview-title">
              <h3 id="wechat-share-preview-title">{t('聊天正文')}</h3>
              {review.text.trim() ? <pre className="wechat-share-text">{review.text}</pre>
                : <p className="wechat-share-empty">{t('这批分享没有可总结的文字。')}</p>}
            </section>
            {review.images > 0 && <section className="wechat-share-card" aria-labelledby="wechat-share-image-title">
              <h3 id="wechat-share-image-title">{review.images === 1 ? t('1 张图片') : tf('{0} 张图片', review.images)}</h3>
              <div className="wechat-share-image-preview">
                {image && <img key={`${imageIndex}:${imageAttempt}`} src={image} alt={tf('图片 {0}', imageIndex + 1)}
                  hidden={!imageReady} onLoad={() => setImageReady(true)}
                  onError={() => { setImageReady(false); setImage(''); setImageError(t('这张图片无法显示。')); }} />}
                {imageError ? <div className="wechat-share-image-state">
                  <p role="alert">{imageError}</p>
                  <button type="button" className="wechat-share-button" onClick={() => setImageAttempt(value => value + 1)}>
                    {t('重新加载图片')}
                  </button>
                </div> : !imageReady && <p className="wechat-share-image-state" role="status">{t('正在加载图片…')}</p>}
              </div>
              {review.images > 1 && <div className="wechat-share-image-nav">
                {Array.from({ length: review.images }, (_, index) =>
                  <button key={index} className="wechat-share-button" type="button" aria-pressed={imageIndex === index}
                    onClick={() => {
                      if (imageIndex === index) return;
                      setImage(''); setImageError(''); setImageReady(false); setImageIndex(index);
                    }}>
                    {tf('图片 {0}', index + 1)}
                  </button>)}
              </div>}
            </section>}
          </div>
          {incomplete && <p className="wechat-share-notice" role="alert">{t('分享包含无法导入的附件，请重新选择文字和图片。')}</p>}
          {review.images > 0 && !incomplete && <p className="wechat-share-image-note">{t('图片随整份聊天正文一起提交，不指定对应消息。')}</p>}
          {busy && <p role="status">{t('正在上传分享内容，请稍候…')}</p>}
          {!signedIn && <p className="wechat-share-notice" role="status">{t('请先登录 AIMyChats；这次分享会暂存在本机。')}</p>}
          {signedIn && !destination && !error && <p role="status">{t('正在确认当前登录…')}</p>}
        </>}
        {error && <p className="wechat-share-notice" role="alert">{error}</p>}
      </>}
    </div>
    <footer className="wechat-share-footer">
      <div className="wechat-share-destination">
        {!submitted && destination && !review.problem && <>
          <strong>{accountName || t('提交至')}</strong>
          <span>{destination.service}</span>
        </>}
      </div>
      <div className="wechat-share-actions">
        {submitted ? <>
          <button type="button" className="wechat-share-button" onClick={onFinish}>{t('关闭')}</button>
          <button type="button" className="wechat-share-button primary" onClick={() => {
            void invoke('devify_auth_open', { url: submitted.detail_url }).catch(reason => toast(errorText(reason)));
          }}>{t('查看总结详情')}</button>
        </> : <>
          <button type="button" className="wechat-share-button" disabled={busy} onClick={() => void finish(false)}>{t('取消导入')}</button>
          {review.fingerprint && (signedIn
            ? error && !destination
              ? <button type="button" className="wechat-share-button primary" disabled={busy}
                  onClick={() => setRecheck(value => value + 1)}>{t('重新检查登录')}</button>
              : <button type="button" className="wechat-share-button primary" disabled={busy || incomplete || imageUnavailable || !destination}
                  onClick={() => void finish(true)}>{busy ? t('正在上传…') : t('提交总结')}</button>
            : <button type="button" className="wechat-share-button primary" disabled={busy} onClick={onLater}>{t('先登录')}</button>)}
        </>}
      </div>
    </footer>
  </dialog>;
}
