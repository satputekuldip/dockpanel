import { useEffect, useRef, type KeyboardEvent } from "react";

export default function TabBar<T extends string>({
  tabs,
  label,
  current,
  onSelect,
}: {
  tabs: readonly { id: T; label: string }[];
  label: string;
  current: T;
  onSelect: (tab: T) => void;
}) {
  const list = useRef<HTMLDivElement>(null);

  // On a phone the bar scrolls; a tab opened from a link must be in view.
  useEffect(() => {
    const bar = list.current;
    const tab = bar?.querySelector<HTMLElement>('[aria-selected="true"]');
    if (bar && tab) bar.scrollLeft = tab.offsetLeft - (bar.clientWidth - tab.offsetWidth) / 2;
  }, [current]);

  const onKey = (e: KeyboardEvent) => {
    const at = tabs.findIndex((t) => t.id === current);
    const to = { ArrowLeft: at - 1, ArrowRight: at + 1, Home: 0, End: tabs.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    const next = tabs[(to + tabs.length) % tabs.length];
    onSelect(next.id);
    list.current?.querySelector<HTMLElement>(`[data-tab="${next.id}"]`)?.focus();
  };

  return (
    <div ref={list} role="tablist" aria-label={label} onKeyDown={onKey} className="relative flex overflow-x-auto rounded-none! border-b border-dark-600">
      {tabs.map((t) => (
        <button
          key={t.id}
          type="button"
          role="tab"
          data-tab={t.id}
          aria-selected={t.id === current}
          tabIndex={t.id === current ? 0 : -1}
          onClick={() => onSelect(t.id)}
          className={`relative px-4 py-2.5 text-sm whitespace-nowrap transition-colors ${
            t.id === current ? "text-dark-50 font-medium" : "text-dark-200 hover:text-dark-50"
          }`}
        >
          {t.id === current && <span aria-hidden className="absolute inset-x-0 bottom-0 h-0.5 bg-rust-400" />}
          {t.label}
        </button>
      ))}
    </div>
  );
}
