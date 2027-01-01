import "./app.css";
import { createRoot } from "react-dom/client";
import { App } from "./app.tsx";
import { wake } from "./bell.ts";
import { start } from "./connection.ts";

// iOS lays its keyboard over the page and moves that up, rather than leave it
// less room.
const view = window.visualViewport;
function fit() {
  if (!view || view.scale > 1.01) return;
  const under = Math.max(0, innerHeight - view.height);
  const root = document.documentElement;
  root.style.setProperty("--height", `${view.height}px`);
  root.style.setProperty("--keys", `${under}px`);
  root.toggleAttribute("data-typing", under > 120);
  scrollTo(0, 0);
}
view?.addEventListener("resize", fit);
view?.addEventListener("scroll", fit);

const root = document.getElementById("root");
if (root) createRoot(root).render(<App />);
wake();
start();
