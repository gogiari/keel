import './style.css';

const rows = [
  { name: 'Olivia Martin', email: 'olivia@example.com', role: 'Admin', status: 'Active' },
  { name: 'Liam Johnson', email: 'liam@example.com', role: 'Editor', status: 'Invited' },
  { name: 'Ava Brown', email: 'ava@example.com', role: 'Viewer', status: 'Active' },
  { name: 'Noah Wilson', email: 'noah@example.com', role: 'Editor', status: 'Suspended' },
];

export default function DataTable() {
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr><th>Name</th><th>Email</th><th>Role</th><th>Status</th></tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.email}>
              <td className="name">{r.name}</td>
              <td className="email">{r.email}</td>
              <td>{r.role}</td>
              <td><span className={`pill pill-${r.status.toLowerCase()}`}>{r.status}</span></td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
