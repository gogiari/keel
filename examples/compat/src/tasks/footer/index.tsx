import './style.css';

const columns = {
  Product: ['Features', 'Integrations', 'Pricing', 'Changelog'],
  Company: ['About', 'Careers', 'Press', 'Contact'],
  Resources: ['Docs', 'Guides', 'Community', 'Status'],
};

export default function Footer() {
  return (
    <div className="page">
      <div className="spacer">Page content</div>
      <footer className="footer">
        <div className="footer-brand">
          <div className="footer-logo">Nimbus</div>
          <p>Cloud tools for modern teams.</p>
        </div>
        {Object.entries(columns).map(([title, links]) => (
          <div key={title} className="footer-col">
            <h4>{title}</h4>
            {links.map((l) => <a key={l} href="#">{l}</a>)}
          </div>
        ))}
        <div className="footer-bottom">© 2026 Nimbus Inc. All rights reserved.</div>
      </footer>
    </div>
  );
}
