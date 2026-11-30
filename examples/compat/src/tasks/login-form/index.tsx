import './style.css';

export default function LoginForm() {
  return (
    <div className="login-wrapper">
      <form className="login-card" onSubmit={(e) => e.preventDefault()}>
        <h1 className="login-title">Welcome back</h1>
        <p className="login-subtitle">Sign in to your account</p>
        <label className="field">
          <span className="field-label">Email</span>
          <input type="email" placeholder="you@example.com" className="input" />
        </label>
        <label className="field">
          <span className="field-label">Password</span>
          <input type="password" placeholder="••••••••" className="input" />
        </label>
        <div className="row">
          <label className="remember"><input type="checkbox" /> Remember me</label>
          <a href="#" className="forgot">Forgot password?</a>
        </div>
        <button type="submit" className="submit">Sign in</button>
      </form>
    </div>
  );
}
