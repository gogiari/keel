import React, { useState } from 'react';
import { createRoot } from 'react-dom/client';
import { AotIsland } from 'keel/aot/react';
import './styles.css';
import { mountAotDashboard } from './aot-components';

function DualPathCoexistenceApp() {
  const [reactClicks, setReactClicks] = useState(0);

  return (
    <div id="coexist-root">
      <div className="coexist-banner">
        <span id="react-shell-status">
          {`React 18 Full-Compat Shell (clicks=${reactClicks}) + AOT Fast Path Island`}
        </span>
        <button
          id="btn-react-shell"
          type="button"
          className="dash-btn"
          onClick={() => setReactClicks((n) => n + 1)}
        >
          React Click
        </button>
      </div>
      <AotIsland id="aot-island-host" mount={mountAotDashboard} />
    </div>
  );
}

const mountEl = document.createElement('div');
mountEl.id = 'app';
document.body.appendChild(mountEl);
createRoot(mountEl).render(<DualPathCoexistenceApp />);
