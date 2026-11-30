import './style.css';

const toasts = [
  { kind: 'success', title: 'Saved', body: 'Your changes have been saved.' },
  { kind: 'warning', title: 'Storage almost full', body: 'You have used 92% of your quota.' },
  { kind: 'error', title: 'Upload failed', body: 'The file exceeds the 10 MB limit.' },
];

export default function Toasts() {
  return (
    <div className="screen">
      <div className="toast-stack">
        {toasts.map((t) => (
          <div key={t.title} className={`toast toast-${t.kind}`}>
            <div className="toast-content">
              <p className="toast-title">{t.title}</p>
              <p className="toast-body">{t.body}</p>
            </div>
            <button className="toast-close">✕</button>
          </div>
        ))}
      </div>
    </div>
  );
}
