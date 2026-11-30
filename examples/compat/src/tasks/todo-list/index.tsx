import { useState } from 'react';
import './style.css';

const initial = [
  { id: 1, text: 'Design the onboarding flow', done: true },
  { id: 2, text: 'Write API documentation', done: false },
  { id: 3, text: 'Review pull requests', done: false },
  { id: 4, text: 'Plan sprint retrospective', done: true },
];

export default function TodoList() {
  const [todos, setTodos] = useState(initial);
  const remaining = todos.filter((t) => !t.done).length;
  return (
    <div className="todo-app">
      <h2>My Tasks <span className="count">{remaining} left</span></h2>
      <ul className="todo-list">
        {todos.map((t) => (
          <li key={t.id} className={t.done ? 'todo done' : 'todo'} onClick={() => setTodos(todos.map((x) => (x.id === t.id ? { ...x, done: !x.done } : x)))}>
            <span className="checkbox">{t.done ? '✓' : ''}</span>
            <span className="todo-text">{t.text}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}
