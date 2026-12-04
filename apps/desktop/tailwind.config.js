/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      colors: {
        obsidian: "#080c14",
        panel: "#111827",
        panelHover: "#182235",
        edge: "#243047"
      }
    }
  },
  plugins: []
};
