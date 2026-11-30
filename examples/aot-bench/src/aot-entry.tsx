import './styles.css';
import { mountAotDashboard } from './aot-components';

const mountEl = document.createElement('div');
mountEl.id = 'app';
document.body.appendChild(mountEl);
mountAotDashboard(mountEl);
