import { mount } from "svelte";
import "./app.css";
import ResearchDigest from "./pages/ResearchDigest.svelte";
import { pageData } from "./lib/data";
import type { ResearchDigestData } from "./lib/types/api";

mount(ResearchDigest, {
  target: document.getElementById("app")!,
  props: { data: pageData<ResearchDigestData>() },
});
