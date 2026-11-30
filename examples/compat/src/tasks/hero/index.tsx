import './style.css';

export default function Hero() {
  return (
    <section className="hero">
      <span className="pill">New · v2.0 is here</span>
      <h1 className="hero-title">Ship beautiful apps<br />without the WebView</h1>
      <p className="hero-sub">Write React and CSS. Run natively everywhere with a GPU-accelerated Rust engine.</p>
      <div className="hero-actions">
        <button className="primary">Start building</button>
        <button className="ghost">View on GitHub →</button>
      </div>
    </section>
  );
}
