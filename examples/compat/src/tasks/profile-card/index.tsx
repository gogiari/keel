import './style.css';

export default function ProfileCard() {
  return (
    <div className="page">
      <div className="profile-card">
        <div className="avatar">JD</div>
        <h2 className="name">Jane Doe</h2>
        <p className="role">Senior Product Designer</p>
        <div className="stats">
          <div className="stat"><span className="stat-value">128</span><span className="stat-label">Posts</span></div>
          <div className="stat"><span className="stat-value">4.2k</span><span className="stat-label">Followers</span></div>
          <div className="stat"><span className="stat-value">312</span><span className="stat-label">Following</span></div>
        </div>
        <div className="actions">
          <button className="btn btn-primary">Follow</button>
          <button className="btn btn-outline">Message</button>
        </div>
      </div>
    </div>
  );
}
