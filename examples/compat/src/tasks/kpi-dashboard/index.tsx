import './style.css';

const kpis = [
  { label: 'Revenue', value: '$48,290', delta: '+12.4%', up: true },
  { label: 'Active users', value: '8,431', delta: '+3.1%', up: true },
  { label: 'Churn rate', value: '2.4%', delta: '-0.6%', up: false },
  { label: 'Avg. order', value: '$64.20', delta: '+1.8%', up: true },
];

export default function KpiDashboard() {
  return (
    <div className="dashboard">
      <header className="dash-header">
        <h1>Overview</h1>
        <span className="date-range">Last 30 days</span>
      </header>
      <div className="kpi-grid">
        {kpis.map((k) => (
          <div className="kpi-card" key={k.label}>
            <p className="kpi-label">{k.label}</p>
            <p className="kpi-value">{k.value}</p>
            <span className={`kpi-delta ${k.up ? 'up' : 'down'}`}>{k.delta}</span>
          </div>
        ))}
      </div>
    </div>
  );
}
