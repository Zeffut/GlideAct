import { mount } from "svelte";
import "./app.css";
import Overlay from "./Overlay.svelte";
import Settings from "./Settings.svelte";

// One bundle, two windows: the overlay (default) and settings (?view=settings).
const view = new URLSearchParams(location.search).get("view");
const app = mount(view === "settings" ? Settings : Overlay, { target: document.getElementById("app")! });

export default app;
