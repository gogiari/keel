import { createRoot } from 'react-dom/client';
import './app.css';
import { App } from './App';

let root = document.getElementById('root');
if (!root) {
  root = document.createElement('div');
  root.id = 'root';
  document.body.appendChild(root);
}

createRoot(root).render(<App />);
