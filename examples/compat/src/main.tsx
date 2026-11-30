// `keel dev examples/compat` previews one task; scripts/compat.mjs renders every task.
import { createRoot } from 'react-dom/client';
import ProfileCard from './tasks/profile-card';

let root = document.getElementById('root');
if (!root) {
  root = document.createElement('div');
  root.id = 'root';
  document.body.appendChild(root);
}
createRoot(root).render(<ProfileCard />);
