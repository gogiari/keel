import './style.css';

const links = ['Products', 'Solutions', 'Pricing', 'Docs', 'Blog'];

export default function Navbar() {
  return (
    <div>
      <nav className="navbar">
        <div className="logo">Acme<span className="logo-dot">.</span></div>
        <ul className="nav-links">
          {links.map((l) => (
            <li key={l}><a href="#" className={l === 'Pricing' ? 'nav-link active' : 'nav-link'}>{l}</a></li>
          ))}
        </ul>
        <div className="nav-actions">
          <a href="#" className="sign-in">Sign in</a>
          <button className="cta">Get started</button>
        </div>
      </nav>
      <main className="content">
        <h1>Build faster with Acme</h1>
        <p>The platform for teams who ship.</p>
      </main>
    </div>
  );
}
