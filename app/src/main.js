import "./app.css";
import { mount } from "svelte";
import App from "./App.svelte";

import { logProblem } from "./lib/store.svelte.js";

// No browser context menu or text selection: this is an app, not a page.
window.addEventListener("contextmenu", (e) => e.preventDefault());

// Script errors in the window go to the log file too.
window.addEventListener("error", (e) =>
  logProblem("error", `${e.message} (${e.filename}:${e.lineno})`),
);
window.addEventListener("unhandledrejection", (e) =>
  logProblem("error", `unhandled: ${e.reason?.stack ?? e.reason}`),
);

export default mount(App, { target: document.getElementById("app") });
