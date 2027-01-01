import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    // Rust compiles these in, and `worker.ts` keeps them on the phone, so each
    // has the same name in every build.
    outDir: "../src/page",
    emptyOutDir: true,
    target: "safari17.2",
    modulePreload: false,
    chunkSizeWarningLimit: 600,
    rolldownOptions: {
      input: { app: "index.html", worker: "src/worker.ts" },
      output: {
        entryFileNames: "[name].js",
        chunkFileNames: "[name].js",
        assetFileNames: "[name][extname]",
      },
    },
  },
  server: {
    // A server that `cargo test -p remote --test page` runs.
    proxy: { "/remote": process.env.MAC ?? "http://localhost:4600" },
  },
});
