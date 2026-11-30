import './style.css';

const colors = ['#fca5a5', '#fdba74', '#fde047', '#86efac', '#67e8f9', '#93c5fd', '#c4b5fd', '#f9a8d4'];

export default function Gallery() {
  return (
    <div className="gallery-page">
      <h2>Gallery</h2>
      <div className="gallery">
        {colors.map((c, i) => (
          <figure key={c} className="tile">
            <div className="thumb" style={{ backgroundColor: c }} />
            <figcaption>Photo {i + 1}</figcaption>
          </figure>
        ))}
      </div>
    </div>
  );
}
