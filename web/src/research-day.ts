import { mount } from "svelte";
import "./app.css";
import ResearchDay from "./pages/ResearchDay.svelte";
import { pageData } from "./lib/data";
import type { ResearchDayData } from "./lib/types/api";

mount(ResearchDay, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchDayData>() },
});
