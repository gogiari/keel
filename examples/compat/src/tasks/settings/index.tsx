import { useState } from 'react';
import './style.css';

const options = [
  { key: 'email', label: 'Email notifications', desc: 'Receive a daily summary by email.' },
  { key: 'push', label: 'Push notifications', desc: 'Get notified about mentions instantly.' },
  { key: 'dark', label: 'Dark mode', desc: 'Use a dark theme across the app.' },
];

export default function Settings() {
  const [on, setOn] = useState<Record<string, boolean>>({ email: true, push: false, dark: true });
  return (
    <div className="settings">
      <h2>Preferences</h2>
      {options.map((o) => (
        <div key={o.key} className="setting-row">
          <div>
            <div className="setting-label">{o.label}</div>
            <div className="setting-desc">{o.desc}</div>
          </div>
          <button
            className={`switch ${on[o.key] ? 'switch-on' : ''}`}
            role="switch"
            aria-checked={on[o.key]}
            onClick={() => setOn({ ...on, [o.key]: !on[o.key] })}
          >
            <span className="knob" />
          </button>
        </div>
      ))}
    </div>
  );
}
