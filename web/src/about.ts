import { mount } from "svelte";
import "./app.css";
import About from "./pages/About.svelte";
import { pageData } from "./lib/data";
import type { AboutData } from "./lib/types/api";

mount(About, {
  target: document.getElementById("app")!,
  props: { data: pageData<AboutData>() },
});
