import { mount } from "svelte";
import "./app.css";
import ResearchPaper from "./pages/ResearchPaper.svelte";
import { pageData } from "./lib/data";
import type { ResearchPaperDetailData } from "./lib/types/api";

mount(ResearchPaper, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchPaperDetailData>() },
});
