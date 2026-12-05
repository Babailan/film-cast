import "./app.css";
import { mount } from "svelte";
import App from "./App.svelte";

// No browser context menu or text selection: this is an app, not a page.
window.addEventListener("contextmenu", (e) => e.preventDefault());

export default mount(App, { target: document.getElementById("app") });
