import { useEffect, useState, type RefObject } from 'react';

export function useDebouncedValue(value: string) {
  const [applied, setApplied] = useState(value);
  useEffect(() => {
    if (value === applied) return;
    const timer = setTimeout(() => setApplied(value), 150);
    return () => clearTimeout(timer);
  }, [value, applied]);
  return applied;
}

/** Fixed-height rows can be windowed without measuring/conserving each DOM node. */
export function useListWindow(ref: RefObject<HTMLElement>, count: number, rowHeight: number) {
  const [viewport, setViewport] = useState({ top: 0, height: 640 });
  const measure = () => {
    const node = ref.current;
    if (!node || node.clientHeight === 0) return;
    const { scrollTop: top, clientHeight: height } = node;
    setViewport(previous => previous.top === top && previous.height === height ? previous : { top, height });
  };
  useEffect(() => {
    const node = ref.current;
    if (!node || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    observer.observe(node);
    return () => observer.disconnect();
  }, [ref]);
  const first = Math.min(Math.floor(viewport.top / rowHeight), Math.max(0, count - 1));
  const start = Math.max(0, first - 4);
  const end = Math.min(count, first + Math.ceil(viewport.height / rowHeight) + 5);
  return { start, end, measure, before: start * rowHeight, after: (count - end) * rowHeight };
}
