// @keel-aot
import { batch, createSignal } from 'keel/aot';

const ROW_COUNT = 100;

export function DashboardShell({ tick, onIncrement, listRef }: {
  tick: () => number;
  onIncrement: () => void;
  listRef: (el: HTMLElement | null) => void;
}) {
  return (
    <div className="dash-root">
      <div className="dash-header">
        <span className="dash-title">Keel 100-Row Dashboard (Compile-Time AOT)</span>
        <div className="dash-controls">
          <span id="counter-value" className="dash-counter">{`tick=${tick()}`}</span>
          <button
            id="btn-increment"
            type="button"
            className="dash-btn"
            onClick={onIncrement}
          >
            Update 100 Rows
          </button>
        </div>
      </div>
      <div className="dash-list" ref={listRef} />
    </div>
  );
}

export function DashboardRow({ idx, score, hot }: {
  idx: number;
  score: () => number;
  hot: () => boolean;
}) {
  return (
    <div className={hot() ? 'row-active' : 'row'}>
      <span className="row-label">{`Service #${idx + 1}`}</span>
      <div className="row-meta">
        <span className="row-score">{`score=${score()}`}</span>
        <span className={hot() ? 'badge-hot' : 'badge-idle'}>
          {hot() ? 'HOT' : 'IDLE'}
        </span>
      </div>
    </div>
  );
}

export function mountAotDashboard(parentEl: HTMLElement) {
  const [tick, setTick] = createSignal(0);
  const rowUnmounts: Array<() => void> = [];
  const rowSetters: Array<{ setScore: (v: number) => void; setHot: (v: boolean) => void }> = [];

  const handleIncrement = () => {
    batch(() => {
      const next = tick() + 1;
      setTick(next);
      for (let idx = 0; idx < ROW_COUNT; idx++) {
        rowSetters[idx].setScore((idx + 1) * 10 + next * 7);
        rowSetters[idx].setHot((idx + next) % 2 === 0);
      }
    });
  };

  let listEl: HTMLElement | null = null;
  const unmountShell = DashboardShell({
    tick,
    onIncrement: handleIncrement,
    listRef: (el) => {
      listEl = el;
    },
  })(parentEl);

  if (listEl) {
    for (let idx = 0; idx < ROW_COUNT; idx++) {
      const [score, setScore] = createSignal((idx + 1) * 10);
      const [hot, setHot] = createSignal(idx % 2 === 0);
      rowSetters.push({ setScore, setHot });
      const unmountRow = DashboardRow({ idx, score, hot })(listEl);
      rowUnmounts.push(unmountRow);
    }
  }

  return () => {
    for (let i = rowUnmounts.length - 1; i >= 0; i--) {
      rowUnmounts[i]();
    }
    unmountShell();
  };
}
