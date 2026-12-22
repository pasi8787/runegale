import type { CSSProperties } from "react";

const gridStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "220px 320px 1fr",
  height: "100vh",
};

const paneStyle: CSSProperties = {
  minHeight: 0,
  minWidth: 0,
};

export function App() {
  return (
    <div style={gridStyle}>
      <aside data-testid="sidebar" style={paneStyle} />
      <section data-testid="thread-list" style={paneStyle} />
      <main data-testid="reading-pane" style={paneStyle} />
    </div>
  );
}