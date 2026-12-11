import { mount } from "svelte";
import "./app.css";
import Overview from "./pages/Overview.svelte";
import { pageData } from "./lib/data";
import type { OverviewData } from "./lib/types/api";

mount(Overview, {
  target: document.getElementById("app")!,
  props: { data: pageData<OverviewData>() },
});
