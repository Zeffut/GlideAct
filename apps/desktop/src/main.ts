import { mount } from "svelte";
import "./app.css";
import Marks from "./Marks.svelte";
import Overlay from "./Overlay.svelte";
import Settings from "./Settings.svelte";

// One bundle, three windows: the overlay (default), settings (?view=settings)
// and the marks drawn over the screen (?view=marks).
const views = { overlay: Overlay, settings: Settings, marks: Marks };
const asked = new URLSearchParams(location.search).get("view");
const view = asked === "settings" || asked === "marks" ? asked : "overlay";
document.documentElement.dataset.view = view;
const app = mount(views[view], { target: document.getElementById("app")! });

export default app;
