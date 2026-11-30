import './style.css';

const items = ['Dashboard', 'Projects', 'Team', 'Calendar', 'Reports', 'Settings'];

export default function SidebarLayout() {
  return (
    <div className="layout">
      <aside className="sidebar">
        <div className="brand">Workspace</div>
        <nav>
          {items.map((i, idx) => (
            <a key={i} href="#" className={idx === 1 ? 'side-item selected' : 'side-item'}>{i}</a>
          ))}
        </nav>
      </aside>
      <main className="main">
        <header className="topbar">
          <h1>Projects</h1>
          <button className="new">+ New project</button>
        </header>
        <div className="cards">
          {['Atlas', 'Borealis', 'Cygnus'].map((p) => (
            <div key={p} className="project">
              <h3>{p}</h3>
              <p>Updated 2 days ago</p>
            </div>
          ))}
        </div>
      </main>
    </div>
  );
}
