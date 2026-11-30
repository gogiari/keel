import React, { useState } from 'react';
import { createRoot } from 'react-dom/client';
import './styles.css';

const ROW_COUNT = 100;
const ROW_INDICES = Array.from({ length: ROW_COUNT }, (_, i) => i);

function DashboardApp() {
  const [tick, setTick] = useState(0);

  return (
    <div className="dash-root">
      <div className="dash-header">
        <span className="dash-title">Keel 100-Row Dashboard (React 18 VDOM)</span>
        <div className="dash-controls">
          <span id="counter-value" className="dash-counter">
            {`tick=${tick}`}
          </span>
          <button
            id="btn-increment"
            type="button"
            className="dash-btn"
            onClick={() => setTick((t) => t + 1)}
          >
            Update 100 Rows
          </button>
        </div>
      </div>
      <div className="dash-list">
        {ROW_INDICES.map((idx) => {
          const score = (idx + 1) * 10 + tick * 7;
          const hot = (idx + tick) % 2 === 0;
          return (
            <div key={idx} className={hot ? 'row-active' : 'row'}>
              <span className="row-label">{`Service #${idx + 1}`}</span>
              <div className="row-meta">
                <span className="row-score">{`score=${score}`}</span>
                <span className={hot ? 'badge-hot' : 'badge-idle'}>
                  {hot ? 'HOT' : 'IDLE'}
                </span>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}

const mountEl = document.createElement('div');
mountEl.id = 'app';
document.body.appendChild(mountEl);
createRoot(mountEl).render(<DashboardApp />);
