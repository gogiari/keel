import './style.css';

export default function ModalOverlay() {
  return (
    <div className="app-bg">
      <p className="behind">Background content that should be dimmed by the overlay.</p>
      <div className="overlay">
        <div className="modal" role="dialog" aria-modal="true">
          <div className="modal-header">
            <h2>Delete project?</h2>
            <button className="close" aria-label="Close">×</button>
          </div>
          <p className="modal-body">This action cannot be undone. All files and settings for <strong>Atlas</strong> will be permanently removed.</p>
          <div className="modal-footer">
            <button className="btn-secondary">Cancel</button>
            <button className="btn-danger">Delete</button>
          </div>
        </div>
      </div>
    </div>
  );
}
