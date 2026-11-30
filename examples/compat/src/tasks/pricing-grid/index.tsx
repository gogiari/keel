import './style.css';

const plans = [
  { name: 'Starter', price: 9, features: ['5 projects', 'Basic analytics', 'Email support'] },
  { name: 'Pro', price: 29, features: ['Unlimited projects', 'Advanced analytics', 'Priority support', 'Custom domains'], featured: true },
  { name: 'Team', price: 79, features: ['Everything in Pro', 'SSO', 'Audit logs'] },
];

export default function PricingGrid() {
  return (
    <section className="pricing">
      <h2 className="pricing-title">Simple, transparent pricing</h2>
      <div className="plans">
        {plans.map((p) => (
          <div key={p.name} className={`plan ${p.featured ? 'plan--featured' : ''}`}>
            {p.featured && <span className="badge">Most popular</span>}
            <h3 className="plan-name">{p.name}</h3>
            <div className="price"><span className="amount">${p.price}</span><span className="period">/month</span></div>
            <ul className="features">
              {p.features.map((f) => <li key={f}>✓ {f}</li>)}
            </ul>
            <button className="choose">Choose {p.name}</button>
          </div>
        ))}
      </div>
    </section>
  );
}
