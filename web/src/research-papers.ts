import { mount } from "svelte";
import "./app.css";
import ResearchPapers from "./pages/ResearchPapers.svelte";
import { pageData } from "./lib/data";
import type { ResearchPapersData } from "./lib/types/api";

mount(ResearchPapers, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchPapersData>() },
});
