import { mount } from "svelte";
import "./app.css";
import Research from "./pages/Research.svelte";
import { pageData } from "./lib/data";
import type { ResearchOverviewData } from "./lib/types/api";

mount(Research, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchOverviewData>() },
});
