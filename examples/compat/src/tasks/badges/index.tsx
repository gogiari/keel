import './style.css';

const tags = [
  ['React', 'blue'], ['TypeScript', 'indigo'], ['Rust', 'orange'], ['WebGPU', 'purple'], ['Design', 'pink'],
  ['Performance', 'green'], ['Accessibility', 'teal'], ['Testing', 'gray'], ['Docs', 'yellow'], ['Beta', 'red'],
];

export default function Badges() {
  return (
    <div className="wrap">
      <h3 className="heading">Topics</h3>
      <div className="tags">
        {tags.map(([t, c]) => <span key={t} className={`tag tag-${c}`}>{t}</span>)}
      </div>
      <h3 className="heading">Status</h3>
      <div className="tags">
        <span className="status"><span className="dot online" />Online</span>
        <span className="status"><span className="dot away" />Away</span>
        <span className="status"><span className="dot offline" />Offline</span>
      </div>
    </div>
  );
}
