import React, { useState } from 'react';

type Tab = 'overview' | 'engine' | 'bench';

const METRICS = [
  { label: 'JS Runtime', value: 'V8 152', detail: 'Snapshot + Fast API (Zero JSON)' },
  { label: 'CSS Engine', value: 'Stylo 0.24', detail: '@layer · var() · :has() · Parallel' },
  { label: 'Layout + GPU', value: 'Taffy + wgpu', detail: 'In-place Arena DOM · Metal SDF' },
];

export function App() {
  const [count, setCount] = useState(0);
  const [tab, setTab] = useState<Tab>('overview');
  const [items, setItems] = useState([
    { id: 1, title: 'Real react-dom/client createRoot', ok: true },
    { id: 2, title: 'Mozilla Stylo @layer + CSS Custom Properties', ok: true },
    { id: 3, title: 'Zero-JSON V8 Fast API -> Rust Arena DOM', ok: true },
  ]);

  const addItem = () => {
    const next = items.length + 1;
    setItems((prev) => [
      ...prev,
      { id: next, title: `Dynamic React node #${next} (count=${count})`, ok: next % 2 === 1 },
    ]);
  };

  return (
    <div className="min-h-screen p-8 flex flex-col gap-6">
      <div className="flex flex-row items-center justify-between">
        <div className="flex flex-col gap-2">
          <div className="text-3xl text-primary">Keel Native Web Engine (v0)</div>
          <div className="text-sm text-muted">
            Standard react-dom + Tailwind CSS layers on Rust Arena DOM · Stylo · Taffy · Parley · V8 · wgpu
          </div>
        </div>
        <div className="px-3 py-1 rounded-full bg-emerald-soft text-emerald text-xs font-semibold">
          WebView-less Native
        </div>
      </div>

      <div className="grid grid-cols-3 gap-4">
        {METRICS.map((m) => (
          <div key={m.label} className="p-6 rounded-xl border bg-surface flex flex-col gap-2">
            <div className="text-xs text-muted">{m.label}</div>
            <div className="text-2xl text-primary">{m.value}</div>
            <div className="text-xs text-muted">{m.detail}</div>
          </div>
        ))}
      </div>

      <div className="p-6 rounded-2xl border bg-surface flex flex-col gap-4">
        <div className="flex flex-row items-center justify-between">
          <div className="flex flex-row gap-2">
            {(['overview', 'engine', 'bench'] as Tab[]).map((t) => (
              <button
                key={t}
                id={`tab-${t}`}
                className={`px-4 py-2 rounded-lg text-sm font-semibold ${
                  tab === t ? 'tab-active' : 'btn-ghost'
                }`}
                onClick={() => setTab(t)}
              >
                {t.toUpperCase()}
              </button>
            ))}
          </div>
          <div className="flex flex-row items-center gap-3">
            <div id="counter-value" className="text-lg text-primary">
              Clicks: {count}
            </div>
            <button
              id="btn-increment"
              className="px-4 py-2 rounded-lg bg-accent text-primary text-sm font-semibold"
              onClick={() => setCount((c) => c + 1)}
            >
              Increment
            </button>
            <button
              id="btn-add"
              className="px-4 py-2 rounded-lg btn-ghost text-sm font-semibold"
              onClick={addItem}
            >
              Add Row
            </button>
          </div>
        </div>

        <div className="text-sm text-muted">
          Active tab: {tab} · Total rows: {items.length}
        </div>

        <div className="flex flex-col gap-2">
          {items.map((item) => (
            <div key={item.id} className="row-card flex flex-row items-center justify-between">
              <div className="text-sm text-primary">{item.title}</div>
              <div className={`px-3 py-1 rounded-full text-xs ${item.ok ? 'pill-ok bg-emerald-soft text-emerald' : 'bg-elevated text-muted'}`}>
                {item.ok ? 'ACTIVE' : 'PENDING'}
              </div>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
