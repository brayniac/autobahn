import { mount } from "svelte";
import "./app.css";
import ResearchFeedback from "./pages/ResearchFeedback.svelte";
import { pageData } from "./lib/data";
import type { ResearchFeedbackData } from "./lib/types/api";

mount(ResearchFeedback, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchFeedbackData>() },
});
