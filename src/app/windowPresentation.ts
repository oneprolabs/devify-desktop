import { invoke, isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useEffect, useState, type RefObject } from 'react';

export function observeMainWindowPresentation(update: (presented: boolean) => void): () => void {
  let stopped = false;
  let version = 0;
  let unlisten: (() => void) | undefined;
  void listen<boolean>('main-window-presented', ({ payload }) => {
    if (!stopped) {
      version++;
      update(payload);
    }
  }, { target: 'main' }).then(async unsubscribe => {
    if (stopped) { unsubscribe(); return; }
    unlisten = unsubscribe;
    const read = version;
    const presented = await invoke<boolean>('main_window_presented');
    // A late IPC read must not overwrite a newer hide/show notification.
    if (!stopped && version === read) update(presented);
  }).catch(() => {});
  return () => { stopped = true; unlisten?.(); };
}

export const WINDOW_REFRESH_DELAY = 2000;

// Native visibility changes immediately. Schedule only display work after
// a brief reopen, and let the first user interaction flush it immediately.
export function deferWindowRefresh(refresh: () => void, target: Window = window) {
  let pending = true;
  const events = ['pointerdown', 'keydown', 'wheel'] as const;
  function cancel() {
    pending = false;
    target.clearTimeout(timer);
    for (const event of events) target.removeEventListener(event, run, true);
  }
  function run() {
    if (!pending) return;
    cancel();
    refresh();
  }
  const timer = target.setTimeout(run, WINDOW_REFRESH_DELAY);
  for (const event of events) target.addEventListener(event, run, { capture: true, passive: true });
  return cancel;
}

export function useMainWindowPresented(): boolean {
  const [presented, setPresented] = useState(true);
  useEffect(() => {
    if (!isTauri() || !/Mac/.test(navigator.platform)) return;
    let hidden = false;
    let cancel: (() => void) | undefined;
    const park = createWindowParking(value => {
      const root = document.documentElement;
      if (!value) root.removeAttribute('data-chat-paint-paused');
      root.toggleAttribute('data-window-parked', value);
      // Let the lists read their scroll position before WebKit skips their layout.
      window.dispatchEvent(new Event('window-parking-changed'));
      if (value) root.setAttribute('data-chat-paint-paused', '');
    });
    const dispose = observeMainWindowPresentation(visible => {
      park(visible);
      if (!visible) {
        hidden = true;
        cancel?.();
        cancel = undefined;
        setPresented(false);
      } else if (hidden && !cancel) {
        cancel = deferWindowRefresh(() => {
          cancel = undefined;
          hidden = false;
          setPresented(true);
        });
      }
    });
    return () => { dispose(); cancel?.(); park(true); };
  }, []);
  return presented;
}

// Keep fast hide/show cycles allocation-free. Restore the visible tree before
// the delayed network refresh, including when the window is shown via the Dock.
export function createWindowParking(setParked: (value: boolean) => void, target: Window = window) {
  let timer: number | undefined;
  let parked = false;
  return (visible: boolean) => {
    if (visible) {
      target.clearTimeout(timer);
      timer = undefined;
      if (parked) setParked(false);
      parked = false;
    } else if (timer === undefined && !parked) {
      timer = target.setTimeout(() => {
        timer = undefined;
        parked = true;
        setParked(true);
      }, 10000);
    }
  };
}

// Unmount the rows but keep the scroller and its scroll range alive.
export function useParkedListHeight(list: RefObject<HTMLDivElement | null>) {
  const [height, setHeight] = useState(0);
  useEffect(() => {
    const update = () => {
      const content = list.current;
      if (!document.documentElement.hasAttribute('data-window-parked')) {
        setHeight(0);
      } else if (content && !content.contains(document.activeElement)) {
        setHeight(content.offsetHeight);
      }
    };
    window.addEventListener('window-parking-changed', update);
    return () => window.removeEventListener('window-parking-changed', update);
  }, [list]);
  return height;
}
