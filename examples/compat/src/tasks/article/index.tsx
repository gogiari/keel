import './style.css';

export default function Article() {
  return (
    <article className="post">
      <p className="eyebrow">Engineering</p>
      <h1>Why we rewrote our renderer in Rust</h1>
      <p className="meta">By <a href="#">Sam Lee</a> · 6 min read</p>
      <p>
        Rendering performance was the number one complaint from our users. After profiling, we found that
        <strong> layout thrashing</strong> and garbage collection pauses accounted for most dropped frames.
        We decided to move the hot path into a <a href="#">retained-mode engine</a> written in Rust.
      </p>
      <blockquote>“The fastest code is the code that never runs.”</blockquote>
      <h2>What changed</h2>
      <p>
        The new engine keeps a persistent tree and only recomputes styles and layout for nodes that actually changed.
        Frame times dropped from 14ms to 3ms on our benchmark, and memory usage fell by a third.
      </p>
    </article>
  );
}
