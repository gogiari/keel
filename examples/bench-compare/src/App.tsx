import { useState } from 'react';

type Tab = 'overview' | 'metrics' | 'items';

const KPI_CARDS = [
  { label: 'Architecture', value: 'React 18', detail: 'Identical TSX + CSS bundle' },
  { label: 'Viewport', value: '960 x 680', detail: 'Fixed desktop benchmark layout' },
  { label: 'Workload', value: 'Interactive', detail: 'Click state + list + tabs' },
];

const INITIAL_ITEMS = [
  { id: 1, title: 'Render KPI summary grid with typography & borders', status: 'READY' },
  { id: 2, title: 'Switch tabs and update active status badge', status: 'READY' },
  { id: 3, title: 'Dispatch click to #btn-increment and commit state', status: 'READY' },
  { id: 4, title: 'Append dynamic list row with flex layout', status: 'PENDING' },
];

export function App() {
  const [count, setCount] = useState(0);
  const [tab, setTab] = useState<Tab>('overview');
  const [items, setItems] = useState(INITIAL_ITEMS);

  const addItem = () => {
    const next = items.length + 1;
    setItems((prev) => [
      ...prev,
      {
        id: next,
        title: `Dynamic benchmark item #${next} (clicks=${count})`,
        status: next % 2 === 0 ? 'READY' : 'PENDING',
      },
    ]);
  };

  return (
    <div className="bench-root">
      <div className="bench-header">
        <div className="bench-title-group">
          <div className="bench-title">Comparative UI Benchmark</div>
          <div className="bench-subtitle">
            Shared React 18 interactive dashboard for Keel, Webviewless, and Headless Chrome
          </div>
        </div>
        <div className="bench-badge">Release n=20</div>
      </div>

      <div className="kpi-row">
        {KPI_CARDS.map((card) => (
          <div key={card.label} className="kpi-card">
            <div className="kpi-label">{card.label}</div>
            <div className="kpi-value">{card.value}</div>
            <div className="kpi-detail">{card.detail}</div>
          </div>
        ))}
      </div>

      <div className="panel">
        <div className="toolbar">
          <div className="tab-group">
            {(['overview', 'metrics', 'items'] as Tab[]).map((t) => (
              <button
                key={t}
                id={`tab-${t}`}
                className={tab === t ? 'btn btn-tab-active' : 'btn btn-ghost'}
                onClick={() => setTab(t)}
              >
                {t.toUpperCase()}
              </button>
            ))}
          </div>
          <div className="action-group">
            <div id="counter-value" className="counter-value">
              Clicks: {count}
            </div>
            <button
              id="btn-increment"
              className="btn btn-primary"
              onClick={() => setCount((c) => c + 1)}
            >
              Increment
            </button>
            <button
              id="btn-add"
              className="btn btn-ghost"
              onClick={addItem}
            >
              Add Row
            </button>
          </div>
        </div>

        <div id="status-line" className="status-line">
          Active tab: {tab} · Total rows: {items.length} · Clicks: {count}
        </div>

        <div className="item-list">
          {items.map((item) => (
            <div key={item.id} className="item-row">
              <div className="item-title">{item.title}</div>
              <div className={item.status === 'READY' ? 'pill pill-ready' : 'pill pill-pending'}>
                {item.status}
              </div>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
